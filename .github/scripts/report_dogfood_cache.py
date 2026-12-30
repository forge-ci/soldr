"""Report compiler reuse and reject restored seeds with zero build hits (#5868)."""

# pyright: strict
from __future__ import annotations

import argparse
import re
import sys
import tomllib
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING, NamedTuple

_SCRIPTS_DIR = Path(__file__).resolve().parent
if str(_SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPTS_DIR))  # pyright: ignore[reportSysPathMutation]
import check_compile_cache_budget as budget  # noqa: E402
from _script_loader import load_script_module  # noqa: E402
from verify_bootstrap_cache import COLD_NOTICE, WARM_ERROR  # noqa: E402

from soldr._env import EnvKey, get  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
if TYPE_CHECKING:
    from ci import fleet_bench as bench
else:
    bench = load_script_module(ROOT / "ci" / "fleet_bench.py", "fleet_bench")

TARGET = budget.DEFAULT_MIN_THIRD_PARTY_HIT_RATE_PCT
PREFIX = re.compile(r"^(?:\d{4}-\d\d-\d\dT[\d:.]+Z\s+)?\s*(?:\d+\.\d+\s+)?")
TOTAL = re.compile(r"soldr: cache (\d+) HIT, (\d+) MISS\b")


def parse_dependency_names(lock: Path) -> set[str]:
    """Use only unambiguous registry/git package names; local and vendored crates stay out."""
    with lock.open("rb") as src:
        packages = tomllib.load(src)["package"]
    external: set[str] = set()
    local: set[str] = {"build_script_build"}
    for package in packages:
        name = package["name"].replace("-", "_")
        (external if package.get("source") else local).add(name)
    return external - local


@dataclass(frozen=True)
class Sample:
    overall: bench.CacheCounts
    dependencies: bench.CacheCounts


def measure(text: str, names: set[str]) -> Sample:
    """Count individual compiler outcomes, never add a footer to its own units."""
    units: list[str] = []
    deps: list[str] = []
    fallback = bench.CacheCounts()
    for raw in text.splitlines():
        line = PREFIX.sub("", bench.ANSI.sub("", raw)).strip()
        if bench.CACHE_LINE.fullmatch(line):
            units.append(line)
            if line.split()[1].replace("-", "_") in names:
                deps.append(line)
        elif summary := TOTAL.match(line):
            fallback = bench.CacheCounts(int(summary[1]), int(summary[2]))
    overall = bench.parse_cache_lines("\n".join(units))
    if overall.hit_ratio is None and fallback.hit_ratio is not None:
        overall = bench.CacheCounts(fallback.hits, fallback.misses, overall.uncacheable)
    return Sample(overall, bench.parse_cache_lines("\n".join(deps)))


def combine(a: bench.CacheCounts, b: bench.CacheCounts) -> bench.CacheCounts:
    return bench.CacheCounts(
        a.hits + b.hits, a.misses + b.misses, a.uncacheable + b.uncacheable
    )


def cells(counts: bench.CacheCounts) -> str:
    ratio = counts.hit_ratio
    rate = "n/a" if ratio is None else f"{ratio:.2%}"
    return f"{counts.hits} | {counts.misses} | {counts.uncacheable} | {rate}"


def render(build: Sample, test: Sample, *, warm: bool) -> str:
    combined = Sample(
        combine(build.overall, test.overall),
        combine(build.dependencies, test.dependencies),
    )
    state = "Warm (cache restored)" if warm else "Cold (no cache restored)"
    lines = [
        "## Setup Soldr compiler cache",
        "",
        f"{state}. Third-party target ≥ {TARGET:g}% on warm runs (report only).",
        "",
        "| Phase | Units | Hits | Misses | Non-cacheable | Hit rate |",
        "|---|---|---:|---:|---:|---:|",
    ]
    for phase, sample in (("Build", build), ("Test", test), ("Combined", combined)):
        lines.append(f"| {phase} | Third-party | {cells(sample.dependencies)} |")
        lines.append(f"| {phase} | Overall | {cells(sample.overall)} |")
    lines.extend(
        (
            "",
            "Third-party counts use named compiler units matching registry or git packages in Cargo.lock. "
            "Unknown names and build scripts count only toward overall totals. "
            "Rates exclude non-cacheable units. No cacheable observations means n/a.",
        )
    )
    if combined.overall.hit_ratio is None:
        lines.append(
            "\nNo cacheable compiler units observed. Cargo may have reused existing build products."
        )
    elif combined.dependencies.hit_ratio is None:
        lines.append("\nNo cacheable third-party units observed.")
    return "\n".join(lines) + "\n"


def read_sample(path: Path, names: set[str]) -> Sample:
    try:
        return measure(path.read_text(encoding="utf-8-sig", errors="replace"), names)
    except OSError:
        print(f"::warning::Could not read dogfood compiler log {path.name}")
        return Sample(bench.CacheCounts(), bench.CacheCounts())


class CliArgs(NamedTuple):
    build_log: Path
    test_log: Path
    cache_matched_key: str


def parse_cli(argv: list[str] | None = None) -> CliArgs:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--build-log", type=Path, required=True)
    parser.add_argument("--test-log", type=Path, required=True)
    parser.add_argument("--cache-matched-key", default="")
    raw = parser.parse_args(argv)
    return CliArgs(
        build_log=raw.build_log,
        test_log=raw.test_log,
        cache_matched_key=raw.cache_matched_key,
    )


def main(argv: list[str] | None = None) -> int:
    args = parse_cli(argv)
    warm = bool(args.cache_matched_key.strip())
    try:
        names = parse_dependency_names(ROOT / "Cargo.lock")
    except (OSError, ValueError, KeyError, TypeError):
        print(
            "::warning::Missing or invalid Cargo.lock. Only overall counts are available."
        )
        names = set[str]()
    build = read_sample(args.build_log, names)
    test = read_sample(args.test_log, names)
    report = render(build, test, warm=warm)
    print(report)
    deps = combine(build.dependencies, test.dependencies)
    rate = deps.hit_ratio
    if warm and rate is not None and rate * 100 < TARGET:
        print(
            f"::warning::Warm third-party compiler cache hit rate {rate:.2%} "
            f"({deps.hits} hits, {deps.misses} misses) is below {TARGET:g}% (#5868)"
        )
    summary = get(EnvKey.GITHUB_STEP_SUMMARY)
    if summary:
        try:
            with Path(summary).open("a", encoding="utf-8") as stream:
                stream.write(report)
        except OSError:
            print("::warning::Could not append the dogfood cache job summary")
    if not warm:
        print(COLD_NOTICE)
    elif build.overall.misses and not build.overall.hits:
        # Hits from the later test phase may only reuse this run's cold build.
        print(WARM_ERROR)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
