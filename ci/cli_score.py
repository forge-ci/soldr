"""Screen CLI partitions and compare measured pairs. See perf/cli-partition/scoring.md."""

from __future__ import annotations

import argparse
import gzip
import json
import math
import random
from dataclasses import asdict, dataclass
from enum import Enum
from heapq import heapreplace
from pathlib import Path
from statistics import median
from typing import NamedTuple

WEIGHTS = {"gc": 20, "dispatch": 20, "warm": 25, "tests": 35}
TOLERANCE = 0.03
DRAWS = 4000


def read(path: Path) -> dict:
    data = path.read_bytes()
    return json.loads(gzip.decompress(data) if path.suffix == ".gz" else data)


def number(value: float, *, minimum: float = 0) -> float:
    if not math.isfinite(value) or value < minimum:
        raise ValueError(f"invalid measurement {value!r}")
    return value


@dataclass(frozen=True)
class Run:
    wall: float
    rss: float
    cpu: float | None
    link: float | None
    hits: int | None
    misses: int | None
    units: int


def run(sample: dict) -> Run:
    report = sample["report"]
    links = [u["link"] for u in report["units"] if u.get("link") is not None]
    return Run(
        number(sample["wall"], minimum=1e-9),
        number(sample["max_child_rss_kib"], minimum=1),
        sample.get("cpu_seconds"),
        sum(links) if links else None,
        report["hits"],
        report["misses"],
        len(report["units"]),
    )


def controls(sample: dict) -> tuple:
    """Allow relocatable worktrees but keep command, toolchain and job settings fixed."""
    settings = {k: v for k, v in sample["settings"].items() if not k.endswith("_DIR")}
    return (
        sample["command"][1:],
        sample["soldr"],
        sample["compiler"],
        sample["cpu"],
        sample["logical_cpus"],
        sample["ram_kib"],
        settings,
    )


@dataclass(frozen=True)
class Pair:
    before: Run
    after: Run


def paired(root: Path, pairs: list[list[str]], seen: set[Path]) -> list[Pair]:
    observations: list[Pair] = []
    expected = None
    for left, right in pairs:
        paths = [(root / name).resolve() for name in (left, right)]
        for path in paths:
            if path in seen:
                raise ValueError(f"duplicate sample {path}")
            seen.add(path)
        a, b = (read(p) for p in paths)
        identity = (controls(a), a["revision"], b["revision"])
        if controls(a) != controls(b) or (expected and identity != expected):
            raise ValueError(f"mismatched controls or revisions in {left}, {right}")
        expected = identity
        observations.append(Pair(run(a), run(b)))
    if not observations:
        raise ValueError("no sample pairs")
    return observations


@dataclass(frozen=True)
class Interval:
    low: float
    high: float


@dataclass(frozen=True)
class Scenario:
    baseline_seconds: float
    candidate_seconds: float
    delta_seconds: float
    ratio: float
    interval: Interval
    rss_ratio: float
    pairs: list[Pair]


def interval(draws: list[float]) -> Interval:
    ordered = sorted(draws)
    return Interval(ordered[DRAWS // 40], ordered[-1 - DRAWS // 40])


@dataclass(frozen=True)
class Distribution:
    scenario: Scenario
    draws: list[float]


def summarize(pairs: list[Pair], rng: random.Random) -> Distribution:
    ratios = [p.after.wall / p.before.wall for p in pairs]
    draws = [median(rng.choices(ratios, k=len(pairs))) for _ in range(DRAWS)]
    result = Scenario(
        median(p.before.wall for p in pairs),
        median(p.after.wall for p in pairs),
        median(p.after.wall - p.before.wall for p in pairs),
        median(ratios),
        interval(draws),
        median(p.after.rss / p.before.rss for p in pairs),
        pairs,
    )
    return Distribution(result, draws)


@dataclass(frozen=True)
class Layout:
    added: int
    ratio: float
    interval: Interval
    flags: list[str]
    scenarios: dict[str, Scenario]


def evaluate(root: Path, layout: dict, weights: dict[str, float]) -> Layout:
    if type(layout["added"]) is not int or layout["added"] < 0:
        raise ValueError("added must count additional crates")
    if layout["pairs"].keys() != weights.keys():
        raise ValueError("workloads must match the declared weights")
    rng = random.Random(4963)
    seen: set[Path] = set()
    scenarios: dict[str, Scenario] = {}
    flags: list[str] = []
    combined = [0.0] * DRAWS
    total = sum(weights.values())
    for name, weight in sorted(weights.items()):
        sample = summarize(paired(root, layout["pairs"][name], seen), rng)
        group = sample.scenario
        scenarios[name] = group
        for i, draw in enumerate(sample.draws):
            combined[i] += draw * weight / total
        if len(group.pairs) < 7:
            flags.append(f"{name}: fewer than seven pairs")
        if group.ratio > 1.05:
            flags.append(f"{name}: wall regression above 5%")
        if group.rss_ratio > 1.15:
            flags.append(f"{name}: RSS regression above 15%")
    ratio = sum(weights[k] * v.ratio for k, v in scenarios.items()) / total
    bounds = interval(combined)
    if bounds.high >= 1:
        flags.append("no clear overall improvement")
    return Layout(layout["added"], ratio, bounds, flags, scenarios)


@dataclass(frozen=True)
class Decision:
    choice: str
    layouts: dict[str, Layout]


_BASELINE_LAYOUT = "baseline"
_FACADE_CRATE = "soldr-cli"
_INDEX_KEY = "index"


def score(root: Path, plan: dict) -> Decision:
    weights = plan.get("weights", WEIGHTS)
    if not weights or not all(math.isfinite(v) and v > 0 for v in weights.values()):
        raise ValueError("provide positive finite weights")
    if not plan["layouts"] or _BASELINE_LAYOUT in plan["layouts"]:
        raise ValueError("provide a named alternative to baseline")
    layouts = {
        name: evaluate(root, spec, weights) for name, spec in plan["layouts"].items()
    }
    candidates = [(0, 1.0, "baseline")]
    candidates += [(v.added, v.ratio, k) for k, v in layouts.items() if not v.flags]
    limit = min(ratio for _, ratio, _ in candidates) * (1 + TOLERANCE)
    choice = (
        "baseline" if limit >= 1 else min(c for c in candidates if c[1] <= limit)[2]
    )
    return Decision(choice, layouts)


@dataclass(frozen=True)
class Edit:
    package: str
    seconds: float


@dataclass(frozen=True)
class Estimate:
    added: int
    finish: float
    facade_start: float
    facade_duration: float
    edits: list[Edit]


def ready(unit: dict, starts: dict[int, float]) -> float:
    """Use first observed metadata unlock when available, otherwise estimate it."""
    children = unit.get("metadata_unlocks", [])
    if children:
        return min(starts[i] for i in children)
    frontend = unit.get("frontend")
    return unit["start"] + (unit["duration"] if frontend is None else frontend)


@dataclass(frozen=True, order=True)
class Sibling:
    start: float
    name: str
    duration: float
    metadata: float
    moved: float
    added: bool


def sibling(
    cut: dict, libs: dict[str, dict], starts: dict[int, float], overhead: float
) -> Sibling:
    name = cut["package"]
    deps = cut["ready_after"]
    if _FACADE_CRATE in deps or name == _FACADE_CRATE:
        raise ValueError("only independent sibling cuts are supported")
    released = max((ready(libs[d], starts) for d in deps), default=0.0)
    duration = number(cut["duration"])
    frontend = number(cut["frontend"])
    if frontend > duration:
        raise ValueError("frontend exceeds cut duration")
    if name in libs:
        original = libs[name]
        return Sibling(
            max(released, original["start"]),
            name,
            duration + original["duration"],
            frontend + ready(original, starts) - original["start"],
            duration,
            False,
        )
    return Sibling(
        released, name, duration + overhead, frontend + overhead, duration, True
    )


def schedule(cli: dict, tail: float, cuts: list[Sibling], jobs: int) -> Estimate:
    """Simulate changed siblings against fixed upstream availability on a warm build."""
    free = [0.0] * jobs
    start = cli["start"]
    duration = number(cli["duration"] - sum(c.moved for c in cuts))
    edits = [Edit("dispatch", duration + tail)]
    for c in sorted(cuts):
        at = max(free[0], c.start)
        heapreplace(free, at + c.duration)
        start = max(start, at + c.metadata)
        edit_start = c.duration if jobs == 1 else c.metadata
        edits.append(Edit(c.name, max(c.duration, edit_start + duration) + tail))
    start = max(start, free[0])
    finish = max(max(free), start + duration) + tail
    return Estimate(sum(c.added for c in cuts), finish, start, duration, edits)


def model(root: Path, plan: dict) -> dict[str, Estimate]:
    sample = read(root / plan["sample"])
    units = sample["report"]["units"]
    libs = {u["package"]: u for u in units if not u["target"]}
    starts = {u[_INDEX_KEY]: u["start"] for u in units if _INDEX_KEY in u}
    cli = libs[_FACADE_CRATE]
    tail = number(sample["wall"] - cli["start"] - cli["duration"])
    overhead = number(plan["overhead"])
    jobs = plan["jobs"]
    if not isinstance(jobs, int) or jobs < 1:
        raise ValueError("jobs must be a positive integer")
    if _BASELINE_LAYOUT in plan["layouts"]:
        raise ValueError("baseline is reserved for the unmodified layout")
    results = {"baseline": schedule(cli, tail, [], jobs)}
    for name, layout in plan["layouts"].items():
        packages = {cut["package"] for cut in layout}
        dependencies = {d for cut in layout for d in cut["ready_after"]}
        if packages & dependencies or len(packages) != len(layout):
            raise ValueError("cuts must be distinct independent siblings")
        cuts = [sibling(cut, libs, starts, overhead) for cut in layout]
        results[name] = schedule(cli, tail, cuts, jobs)
    return results


class _ScoreMode(Enum):
    SCORE = "score"
    MODEL = "model"


class _CliArgs(NamedTuple):
    mode: _ScoreMode
    plan: Path


def _parse_cli_args(parser: argparse.ArgumentParser) -> _CliArgs:
    raw = parser.parse_args()
    if not isinstance(raw.mode, str) or not isinstance(raw.plan, Path):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(mode=_ScoreMode(raw.mode), plan=raw.plan)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("score", "model"))
    parser.add_argument("plan", type=Path)
    args = _parse_cli_args(parser)
    plan = read(args.plan)
    if args.mode is _ScoreMode.SCORE:
        result = asdict(score(args.plan.parent, plan))
    else:
        result = {k: asdict(v) for k, v in model(args.plan.parent, plan).items()}
    print(json.dumps(result, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
