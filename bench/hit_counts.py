#!/usr/bin/env python3
"""Cache hit counts for the published benchmarks, and the gate on them (soldr#4632).

The published benchmarks used to record wall time only, so a lost cache hit
looked like noise: the README sibling-checkout cell read 3.0 s against 0.6 s
for four months because 4 of its 35 units missed, and nothing flagged it. A
hit count is exact where a single wall-time sample on a shared runner is not,
so the gate compares hit counts, never wall time.

SOURCE OF TRUTH
    Every cache-enabled ``soldr cargo build`` prints, on stderr:

    * one ``soldr[cache] <crate> [HIT!]`` / ``[MISS]`` / ``[NC]`` line per
      resolved compile, read from the embedded zccache compile journal and
      scoped to this build's target dir
      (``crates/soldr-cli/src/cargo_front_door/cache_states.rs``
      ``render_line``), and
    * one ``soldr: cache N HIT, M MISS (...)`` summary from the build-scoped
      session stats (``cache_stats_message`` in the same file).

    The summary is the count; the per-unit ``[MISS]`` lines name the crates.
    Both may carry an elapsed-seconds prefix and ANSI color on CI.

COMMANDS
    parse LOG...       Print one cell's counts as JSON. Each LOG is one sample
                       of the cell; the cell reports its worst sample (fewest
                       hits) and the union of missed crates over all samples.
    gate [--comparison FILE] [--canaries FILE] [--expectations FILE]
                       Fail (exit 1) naming the missed crates when a cell that
                       should be all-hit is not, when a sibling cell has fewer
                       hits than its clean-target cell, or when an
                       expected-miss entry has gone stale.

EXPECTED MISSES
    ``bench/cache_hit_expectations.json`` lists the misses that are known and
    tracked, each with the issue that removes it. The sibling cells with an
    external target dir miss the crates that include a generated file from
    ``OUT_DIR`` (plus their dependents) until forge-ci/zccache#2359 is pinned.
    An entry is exact: a crate it lists that starts to hit fails the gate as
    stale, so the entry has to be deleted when the fix lands, and the gate then
    guards the fix.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from collections import Counter
from dataclasses import dataclass
from pathlib import Path
from typing import Any, NamedTuple

HERE = Path(__file__).resolve().parent
DEFAULT_EXPECTATIONS = HERE / "cache_hit_expectations.json"

_ANSI = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")
_SUMMARY = re.compile(r"soldr: cache (\d+) HIT, (\d+) MISS")
_UNIT = re.compile(r"soldr\[cache\] (\S+) \[(HIT!|MISS|NC)\]")


@dataclass(frozen=True)
class MissCount:
    """How many ``[MISS]`` units named one crate."""

    crate: str
    units: int


def _units_for(misses: tuple[MissCount, ...], crate: str) -> int:
    return next((m.units for m in misses if m.crate == crate), 0)


@dataclass(frozen=True)
class SampleCounts:
    """One build's hit/miss summary and per-unit misses."""

    hits: int | None
    misses: int | None
    # Missed crates in first-seen order, each with its [MISS] line count.
    missed: tuple[MissCount, ...] = ()

    @property
    def missed_crates(self) -> list[str]:
        return [m.crate for m in self.missed]


def parse_log(text: str) -> SampleCounts:
    """Parse one build's stderr. ``hits``/``misses`` are None with no summary."""
    hits: int | None = None
    misses: int | None = None
    missed = Counter()
    for raw in text.splitlines():
        line = _ANSI.sub("", raw)
        summary = _SUMMARY.search(line)
        if summary:
            # A build prints one summary; keep the last if a log holds more.
            hits, misses = int(summary.group(1)), int(summary.group(2))
            continue
        unit = _UNIT.search(line)
        if unit and unit.group(2) == "MISS":
            name = unit.group(1)
            missed[name] = missed.get(name, 0) + 1
    return SampleCounts(
        hits, misses, tuple(MissCount(name, n) for name, n in missed.items())
    )


@dataclass(frozen=True)
class CellCounts:
    """A benchmark cell's counts aggregated over its samples."""

    hits: int | None
    misses: int | None
    # Each missed crate with the most [MISS] lines it had in any one sample.
    missed_units: tuple[MissCount, ...]
    per_sample: list[SampleCounts]

    @property
    def missed_crates(self) -> list[str]:
        return [m.crate for m in self.missed_units]

    def units_for(self, crate: str) -> int:
        return _units_for(self.missed_units, crate)

    def to_json(self) -> dict:
        """The published row fields (a JSON object at the output boundary)."""
        return {
            "hits": self.hits,
            "misses": self.misses,
            "missed_crates": self.missed_crates,
            "missed_units": {m.crate: m.units for m in self.missed_units},
            "per_sample": [
                {"hits": s.hits, "misses": s.misses, "missed_crates": s.missed_crates}
                for s in self.per_sample
            ],
        }


def aggregate(samples: list[SampleCounts]) -> CellCounts:
    """Report the worst sample's counts and every crate any sample missed.

    A sample with no summary makes the whole cell unknown (None): the gate
    cannot vouch for a cell it could not read.
    """
    most = Counter()
    for sample in samples:
        for miss in sample.missed:
            most[miss.crate] = max(most[miss.crate], miss.units)
    if not samples or any(s.hits is None or s.misses is None for s in samples):
        hits = misses = None
    else:
        worst = min(samples, key=lambda s: (s.hits or 0, -(s.misses or 0)))
        hits, misses = worst.hits, worst.misses
    return CellCounts(
        hits=hits,
        misses=misses,
        missed_units=tuple(MissCount(name, n) for name, n in most.items()),
        per_sample=list(samples),
    )


def counts_from_json(row: Any) -> CellCounts | None:
    """Read counts back from a published row; None when the row has none."""
    if not isinstance(row, dict):
        return None
    hits, misses = row.get("hits"), row.get("misses")
    crates = row.get("missed_crates")
    units = row.get("missed_units")
    if not isinstance(crates, list):
        return None
    unit_counts = units if isinstance(units, dict) else {}
    missed_units = tuple(
        MissCount(
            str(name),
            unit_counts[name] if isinstance(unit_counts.get(name), int) else 1,
        )
        for name in crates
    )
    return CellCounts(
        hits=hits if isinstance(hits, int) else None,
        misses=misses if isinstance(misses, int) else None,
        missed_units=missed_units,
        per_sample=[],
    )


@dataclass(frozen=True)
class ExpectedMiss:
    cell: str
    crates: frozenset[str]
    issue: str


@dataclass(frozen=True)
class Expectations:
    # Comparison scenario keys whose soldr cell must hit every unit.
    comparison_all_hit: tuple[str, ...]
    # The clean-target scenario a sibling cell's hit count is compared to.
    comparison_baseline: str
    # Comparison scenarios held to the baseline's hit count.
    comparison_siblings: tuple[str, ...]
    canaries_all_hit: tuple[str, ...]
    expected_misses: dict[str, ExpectedMiss]

    @classmethod
    def load(cls, path: Path) -> Expectations:
        doc = json.loads(path.read_text(encoding="utf-8"))
        comparison = doc["comparison"]
        misses: dict[str, ExpectedMiss] = {}
        for entry in doc.get("expected_misses", []):
            cell = str(entry["cell"])
            issue = str(entry["issue"])
            crates = entry["crates"]
            if not issue or not isinstance(crates, list) or not crates:
                raise ValueError(
                    f"{path}: expected miss {cell!r} needs crates and an issue"
                )
            if cell in misses:
                raise ValueError(f"{path}: duplicate expected miss for {cell!r}")
            misses[cell] = ExpectedMiss(cell, frozenset(map(str, crates)), issue)
        return cls(
            comparison_all_hit=tuple(comparison["all_hit"]),
            comparison_baseline=str(comparison["baseline"]),
            comparison_siblings=tuple(comparison["siblings"]),
            canaries_all_hit=tuple(doc["canaries"]["all_hit"]),
            expected_misses=misses,
        )


@dataclass(frozen=True)
class Baseline:
    """The clean-target cell a sibling cell's hit count is held to."""

    cell: str
    counts: CellCounts


def check_cell(
    cell: str,
    counts: CellCounts | None,
    expectations: Expectations,
    baseline: Baseline | None = None,
) -> list[str]:
    """Every gate failure for one all-hit cell, each naming the cause."""
    if counts is None or counts.hits is None or counts.misses is None:
        return [
            f"{cell}: no `soldr: cache N HIT, M MISS` summary in the build log, "
            "so its hits cannot be verified"
        ]
    errors: list[str] = []
    expected = expectations.expected_misses.get(cell)
    allowed = expected.crates if expected else frozenset()
    missed = set(counts.missed_crates)
    unexpected = [name for name in counts.missed_crates if name not in allowed]
    if unexpected:
        errors.append(
            f"{cell}: {counts.hits} HIT, {counts.misses} MISS; missed "
            f"{', '.join(unexpected)}"
        )
    if counts.misses and not missed:
        errors.append(
            f"{cell}: {counts.misses} MISS but no per-unit `soldr[cache] ... [MISS]` "
            "lines name them"
        )
    if expected:
        stale = sorted(expected.crates - missed)
        if stale:
            errors.append(
                f"{cell}: {', '.join(stale)} now hit; delete them from the "
                f"expected misses for this cell in {DEFAULT_EXPECTATIONS.name} "
                f"(tracked by {expected.issue}) so the gate guards the fix"
            )
    if baseline is not None:
        base = baseline.counts
        shortfall = sum(counts.units_for(name) for name in allowed)
        if base.hits is not None and counts.hits + shortfall < base.hits:
            errors.append(
                f"{cell}: {counts.hits} HIT is fewer than the {base.hits} HIT of "
                f"clean-target cell {baseline.cell}"
                + (f" beyond the {shortfall} expected misses" if shortfall else "")
            )
    return errors


@dataclass(frozen=True)
class SoldrRow:
    """One soldr result row of comparison.json."""

    benchmark: str
    scenario: str
    row: Any


# stringly: edge
def _soldr_rows(document: Any) -> list[SoldrRow]:
    results = document.get("results") if isinstance(document, dict) else None
    return [
        SoldrRow(str(row.get("benchmark")), str(row.get("scenario_key")), row)
        for row in (results if isinstance(results, list) else [])
        if isinstance(row, dict) and row.get("tool") == "soldr"
    ]


def _find(rows: list[SoldrRow], benchmark: str, scenario: str) -> SoldrRow | None:
    # The last row wins, as in the README renderer.
    found = None
    for row in rows:
        if (row.benchmark, row.scenario) == (benchmark, scenario):
            found = row
    return found


def gate_comparison(document: Any, expectations: Expectations) -> list[str]:
    rows = _soldr_rows(document)
    benchmarks = sorted({row.benchmark for row in rows})
    if not benchmarks:
        return ["comparison: no soldr result rows to gate"]
    errors: list[str] = []
    base_key = expectations.comparison_baseline
    for benchmark in benchmarks:
        base_row = _find(rows, benchmark, base_key)
        base_counts = counts_from_json(base_row.row) if base_row else None
        for scenario in expectations.comparison_all_hit:
            found = _find(rows, benchmark, scenario)
            if found is None:
                errors.append(f"comparison/{benchmark}/{scenario}: cell missing")
                continue
            baseline = None
            if scenario in expectations.comparison_siblings and base_counts is not None:
                baseline = Baseline(f"comparison/{benchmark}/{base_key}", base_counts)
            errors.extend(
                check_cell(
                    f"comparison/{benchmark}/{scenario}",
                    counts_from_json(found.row),
                    expectations,
                    baseline,
                )
            )
    return errors


def gate_canaries(document: Any, expectations: Expectations) -> list[str]:
    cache = document.get("cache") if isinstance(document, dict) else None
    if not isinstance(cache, dict):
        return ["canaries: no `cache` hit counts in canaries.json"]
    errors: list[str] = []
    for name in expectations.canaries_all_hit:
        errors.extend(
            check_cell(
                f"canaries/{name}", counts_from_json(cache.get(name)), expectations
            )
        )
    return errors


class _ParseArgs(NamedTuple):
    logs: list[str]


class _GateArgs(NamedTuple):
    comparison: str | None
    canaries: str | None
    expectations: str


def parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _ParseArgs | _GateArgs:
    raw = parser.parse_args(argv)
    if raw.command == "parse":
        return _ParseArgs(logs=raw.logs)
    if raw.command == "gate":
        return _GateArgs(
            comparison=raw.comparison,
            canaries=raw.canaries,
            expectations=raw.expectations,
        )
    return parser.error("unknown subcommand")


def _cmd_parse(args: _ParseArgs) -> int:
    samples = []
    for path in args.logs:
        try:
            text = Path(path).read_text(encoding="utf-8", errors="replace")
        except OSError as exc:
            # An unreadable sample is an unknown one: the cell reports null
            # counts and the gate fails it rather than this script crashing.
            print(f"hit_counts parse: {path}: {exc}", file=sys.stderr)
            text = ""
        samples.append(parse_log(text))
    # Compact on one line: run_comparison.sh splits its fields on spaces.
    print(json.dumps(aggregate(samples).to_json(), separators=(",", ":")))
    return 0


def _cmd_gate(args: _GateArgs) -> int:
    expectations = Expectations.load(Path(args.expectations))
    errors: list[str] = []
    checked = []
    if args.comparison:
        checked.append("comparison")
        errors.extend(
            gate_comparison(
                json.loads(Path(args.comparison).read_text(encoding="utf-8")),
                expectations,
            )
        )
    if args.canaries:
        checked.append("canaries")
        errors.extend(
            gate_canaries(
                json.loads(Path(args.canaries).read_text(encoding="utf-8")),
                expectations,
            )
        )
    if not checked:
        print("hit_counts gate: pass --comparison and/or --canaries", file=sys.stderr)
        return 2
    for error in errors:
        print(f"::error title=cache hit gate (soldr#4632)::{error}")
    if errors:
        print(f"cache hit gate: FAILED ({len(errors)} problem(s))", file=sys.stderr)
        return 1
    print(f"cache hit gate: ok ({', '.join(checked)})")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Benchmark cache hit counts (soldr#4632)."
    )
    sub = parser.add_subparsers(dest="command", required=True)
    parse = sub.add_parser("parse", help="print one cell's counts as JSON")
    parse.add_argument("logs", nargs="+", help="one build log per sample")
    gate = sub.add_parser("gate", help="fail on lost cache hits")
    gate.add_argument("--comparison", help="benchmark-output/comparison.json")
    gate.add_argument("--canaries", help="benchmark-output/canaries.json")
    gate.add_argument("--expectations", default=str(DEFAULT_EXPECTATIONS))
    args = parse_cli_args(parser, argv)
    if isinstance(args, _ParseArgs):
        return _cmd_parse(args)
    return _cmd_gate(args)


if __name__ == "__main__":
    sys.exit(main())
