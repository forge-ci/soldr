#!/usr/bin/env python3
"""Compare two soldr binaries on soldr itself (soldr#4781, soldr#4772).

Each binary runs the same fixed scenario sequence in its own private
``SOLDR_CACHE_DIR``. Every scenario after the first gets a fresh
``CARGO_TARGET_DIR``, so a fast scenario reflects the compile cache, not
Cargo's own fingerprints. Sessions of the two binaries are interleaved
(A, B, then B, A) so host drift lands on both sides.

Scenarios, in order, sharing one cache root per session:

``first-compile``
    ``soldr cargo check`` of a one-file fixture crate against the empty root.
    The first cacheable compile is what brings the broker and daemon up
    (soldr#2424), so its wall time is the cold-start cost a real build pays.
``clippy-cold``
    ``soldr cargo clippy -p <package>`` with an empty cache.
``clippy-warm``
    The same Clippy run in a new target dir: what the cache serves.
``dylint-after-clippy``
    ``soldr cargo dylint --all -- -p <package>`` in a new target dir. Its
    hit count is the cross-tool sharing #4774 is about.
``test-build``
    ``soldr cargo test -p <package> --no-run`` in a new target dir.

Per scenario the report records wall time, the CPU time and peak RSS of the
soldr front door and the cargo it drives (compiles run inside the soldr
daemon and are not counted there), and the ``soldr[cache] <unit> [HIT!]`` /
``[MISS]`` / ``[NC]`` lines soldr prints as each unit resolves. Verdict
reuse is turned off (``SOLDR_VERDICTS=off``) so a repeat run really runs.

The machine must be quiet for the numbers to mean anything. The run refuses
to start when the one-minute load average per CPU is above
``--max-load-per-cpu`` (default 0.5) unless ``--allow-busy`` is given, and
then every report carries the load it ran under.

Usage::

    uv run --no-project --python 3.13 python ci/fleet_bench.py \\
        --baseline ~/.local/bin/soldr --candidate target/debug/soldr \\
        --runs 2 --out-json bench.json --out-md bench.md
"""

from __future__ import annotations

import argparse
import asyncio
import json
import os
import re
import resource
import shutil
import statistics
import sys
import tempfile
import time
from dataclasses import asdict, dataclass, field
from enum import Enum
from pathlib import Path
from typing import Callable, Iterable, NamedTuple, Sequence

REPO_ROOT = Path(__file__).resolve().parents[1]
for _p in (REPO_ROOT / "src", REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

from _tools import (  # noqa: E402
    AsyncSoldrClient,
    AsyncSoldrManifest,
    AsyncSoldrOptions,
    SoldrCargoCheck,
    SoldrCargoClippy,
    SoldrCargoDylint,
    SoldrCargoRequest,
    SoldrCargoSubcommand,
    SoldrCargoTest,
    SoldrDaemonAction,
    StdioMode,
)

from soldr import _env  # noqa: E402
from soldr._env import EnvKey, EnvMap  # noqa: E402

SCENARIOS: tuple[str, ...] = (
    "first-compile",
    "clippy-cold",
    "clippy-warm",
    "dylint-after-clippy",
    "test-build",
)

# `soldr[cache] <unit> [HIT!]` -- see cargo_front_door/cache_states.rs.
CACHE_LINE = re.compile(r"soldr\[cache\]\s+\S+\s+\[(HIT!|MISS|NC)\]")
ANSI = re.compile(r"\x1b\[[0-9;]*m")

DEFAULT_MAX_LOAD_PER_CPU = 0.5
# soldr refuses to build below 5 GiB free; each session needs several target dirs.
DEFAULT_MIN_FREE_GIB = 20.0
SCENARIO_TIMEOUT_SECS = 3600


@dataclass(frozen=True)
class CacheCounts:
    """Per-unit cache outcomes soldr reported for one scenario."""

    hits: int = 0
    misses: int = 0
    uncacheable: int = 0

    @property
    def hit_ratio(self) -> float | None:
        """Hits over cacheable units, or None when nothing was cacheable."""
        cacheable = self.hits + self.misses
        return None if cacheable == 0 else self.hits / cacheable


def parse_cache_lines(stderr: str) -> CacheCounts:
    """Count soldr's per-unit HIT/MISS/NC annotations, ignoring colour codes."""
    hits = misses = uncacheable = 0
    for match in CACHE_LINE.finditer(ANSI.sub("", stderr)):
        outcome = match.group(1)
        if outcome == "HIT!":
            hits += 1
        elif outcome == "MISS":
            misses += 1
        else:
            uncacheable += 1
    return CacheCounts(hits, misses, uncacheable)


@dataclass(frozen=True)
class LoadVerdict:
    """Whether the host is quiet enough to benchmark."""

    load_1m: float
    cpus: int
    max_load_per_cpu: float

    @property
    def per_cpu(self) -> float:
        """One-minute load average divided by the CPU count."""
        return self.load_1m / max(self.cpus, 1)

    @property
    def quiet(self) -> bool:
        """True when the per-CPU load is at or under the limit."""
        return self.per_cpu <= self.max_load_per_cpu


def load_verdict(
    max_load_per_cpu: float,
    loadavg: Callable[[], Sequence[float]] | None = None,
    cpu_count: Callable[[], int | None] | None = None,
) -> LoadVerdict:
    """Read the current load. Injectable for tests.

    The defaults are looked up at call time so a patched ``os`` is honoured.
    """
    load = (loadavg or os.getloadavg)()[0]
    cpus = (cpu_count or os.cpu_count)() or 1
    return LoadVerdict(load, cpus, max_load_per_cpu)


def free_gib(path: Path) -> float:
    """Free space on the volume holding ``path``."""
    return shutil.disk_usage(path).free / 2**30


@dataclass(frozen=True)
class SessionSlot:
    """One interleaved benchmark session (binary label + run index)."""

    label: str
    run: int


def interleaved_sessions(labels: Sequence[str], runs: int) -> list[SessionSlot]:
    """Session order: A,B for even runs and B,A for odd ones."""
    order: list[SessionSlot] = []
    for run in range(runs):
        pair = list(labels) if run % 2 == 0 else list(reversed(labels))
        order.extend(SessionSlot(label=label, run=run) for label in pair)
    return order


@dataclass
class ScenarioResult:  # pylint: disable=too-many-instance-attributes
    """One scenario's measurements in one session."""

    label: str
    run: int
    scenario: str
    exit_code: int
    wall_s: float
    cpu_user_s: float
    cpu_sys_s: float
    peak_child_rss_mib: float
    hits: int
    misses: int
    uncacheable: int
    load_1m: float


def write_first_compile_fixture(directory: Path) -> Path:
    """A one-file library crate; returns its manifest path."""
    (directory / "src").mkdir(parents=True, exist_ok=True)
    manifest = directory / "Cargo.toml"
    manifest.write_text(
        '[package]\nname = "fleet-bench-first-compile"\nversion = "0.0.0"\n'
        'edition = "2021"\n\n[workspace]\n',
        encoding="utf-8",
    )
    (directory / "src" / "lib.rs").write_text(
        "pub fn answer() -> u32 {\n    42\n}\n", encoding="utf-8"
    )
    return manifest


class BenchScenario(Enum):
    FIRST_COMPILE = "first-compile"
    CLIPPY_COLD = "clippy-cold"
    CLIPPY_WARM = "clippy-warm"
    DYLINT_AFTER_CLIPPY = "dylint-after-clippy"
    TEST_BUILD = "test-build"


def parse_bench_scenario(raw: BenchScenario | str) -> BenchScenario | None:
    if isinstance(raw, BenchScenario):
        return raw
    for member in BenchScenario:
        if member.value == raw:
            return member
    return None


def _scenario_cargo_requests(
    scenario: BenchScenario | str, package: str, fixture: Path | None = None
) -> tuple[SoldrCargoSubcommand, ...]:
    parsed = parse_bench_scenario(scenario)
    if parsed is BenchScenario.FIRST_COMPILE:
        manifest = fixture or Path("first-compile-fixture") / "Cargo.toml"
        return (SoldrCargoCheck(manifest_path=manifest),)
    if parsed in (BenchScenario.CLIPPY_COLD, BenchScenario.CLIPPY_WARM):
        # ci-lint: allow GEN-039 benchmark harness measuring raw zccache hit rates
        return (SoldrCargoClippy(packages=(package,)),)
    if parsed is BenchScenario.DYLINT_AFTER_CLIPPY:
        # ci-lint: allow GEN-039 benchmark harness measuring raw zccache hit rates
        return (SoldrCargoDylint(all_libs=True, packages=(package,)),)
    if parsed is BenchScenario.TEST_BUILD:
        return (SoldrCargoTest(packages=(package,), no_run=True),)
    raise ValueError(f"unknown scenario {scenario!r}")


def scenario_argv(
    soldr: str, scenario: BenchScenario | str, package: str, fixture: Path | None = None
) -> list[list[str]]:
    """The command lines one scenario runs, in order."""
    manifest = AsyncSoldrManifest(AsyncSoldrOptions(program=soldr, cwd=REPO_ROOT))
    return [
        list(manifest.render(SoldrCargoRequest(sub)).argv)
        for sub in _scenario_cargo_requests(scenario, package, fixture)
    ]


def session_env(cache_dir: Path, target_dir: Path) -> EnvMap:
    """Private cache and target dirs. RUSTUP_HOME is pinned to the host's.

    Fresh private roots with a soldr-managed rustup race on
    ``rustup component add`` and can lose ``rustc-dev``; pinning the host
    rustup home avoids it (observed in soldr#4779's benchmarks).
    """
    values: dict[EnvKey, str] = {
        EnvKey.SOLDR_CACHE_DIR: str(cache_dir),
        EnvKey.CARGO_TARGET_DIR: str(target_dir),
        # A verdict hit skips the tool entirely ("inputs match a passing run"),
        # which would time a no-op instead of the cache.
        EnvKey.SOLDR_VERDICTS: "off",
    }
    if not _env.is_set(EnvKey.RUSTUP_HOME):
        values[EnvKey.RUSTUP_HOME] = str(Path.home() / ".rustup")
    return _env.child_env(
        values=values,
        remove=(
            EnvKey.RUSTC_WRAPPER,
            EnvKey.SOLDR_BUILD_SESSION_ID,
            EnvKey.SOLDR_BROKER_SERVICE,
        ),
    )


@dataclass(frozen=True)
class MeasuredCommand:
    """Exit code and resource usage for one measured child command."""

    exit_code: int
    user_s: float
    sys_s: float
    peak_rss_mib: float


def _run_measured(
    client: AsyncSoldrClient,
    sub: SoldrCargoSubcommand,
    process_env: EnvMap,
    log_path: Path,
) -> MeasuredCommand:
    """Run one command via ``AsyncSoldrClient`` and return child rusage delta."""
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    res = asyncio.run(
        client.cargo(
            sub,
            cwd=REPO_ROOT,
            env=_env.child_env(base=process_env),
            stdio_mode=StdioMode.MERGE_STDERR,
            stdout_path=log_path,
            deadline_secs=float(SCENARIO_TIMEOUT_SECS),
            check=False,
        )
    )
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    return MeasuredCommand(
        exit_code=res.returncode,
        user_s=max(0.0, after.ru_utime - before.ru_utime),
        sys_s=max(0.0, after.ru_stime - before.ru_stime),
        peak_rss_mib=after.ru_maxrss / 1024.0,
    )


def run_scenario(  # pylint: disable=too-many-arguments,too-many-locals
    *,
    label: str,
    run: int,
    scenario: str,
    soldr: str,
    package: str,
    process_env: EnvMap,
    log_dir: Path,
    fixture: Path | None = None,
) -> ScenarioResult:
    """Run one scenario, capturing its output to a log file."""
    load = os.getloadavg()[0]
    start = time.monotonic()
    exit_code = 0
    user = system = peak = 0.0
    log_path = log_dir / f"{label}-run{run}-{scenario}.log"
    client = AsyncSoldrClient(AsyncSoldrOptions(program=soldr, cwd=REPO_ROOT))
    for sub in _scenario_cargo_requests(scenario, package, fixture):
        measured = _run_measured(client, sub, process_env, log_path)
        exit_code = exit_code or measured.exit_code
        user += measured.user_s
        system += measured.sys_s
        peak = max(peak, measured.peak_rss_mib)
    wall = time.monotonic() - start
    counts = parse_cache_lines(log_path.read_text(encoding="utf-8", errors="replace"))
    return ScenarioResult(
        label=label,
        run=run,
        scenario=scenario,
        exit_code=exit_code,
        wall_s=round(wall, 2),
        cpu_user_s=round(user, 2),
        cpu_sys_s=round(system, 2),
        peak_child_rss_mib=round(peak, 1),
        hits=counts.hits,
        misses=counts.misses,
        uncacheable=counts.uncacheable,
        load_1m=round(load, 2),
    )


def run_session(  # pylint: disable=too-many-arguments
    *,
    label: str,
    run: int,
    soldr: str,
    package: str,
    work_dir: Path,
    log_dir: Path,
) -> list[ScenarioResult]:
    """All scenarios for one binary, sharing one private cache root."""
    session_dir = Path(tempfile.mkdtemp(prefix=f"{label}-run{run}-", dir=work_dir))
    cache_dir = session_dir / "soldr-cache"
    fixture = write_first_compile_fixture(session_dir / "first-compile-fixture")
    results: list[ScenarioResult] = []
    try:
        for index, scenario in enumerate(SCENARIOS):
            target_dir = session_dir / f"target-{index}"
            process_env = session_env(cache_dir, target_dir)
            results.append(
                run_scenario(
                    label=label,
                    run=run,
                    scenario=scenario,
                    soldr=soldr,
                    package=package,
                    process_env=process_env,
                    log_dir=log_dir,
                    fixture=fixture,
                )
            )
    finally:
        stop_log = log_dir / f"{label}-run{run}-daemon-stop.log"
        stop_env = session_env(cache_dir, session_dir / "target-stop")
        stop_client = AsyncSoldrClient(AsyncSoldrOptions(program=soldr, cwd=REPO_ROOT))
        asyncio.run(
            stop_client.daemon(
                SoldrDaemonAction.STOP,
                cwd=REPO_ROOT,
                env=_env.child_env(base=stop_env),
                stdio_mode=StdioMode.MERGE_STDERR,
                stdout_path=stop_log,
                deadline_secs=120.0,
                check=False,
            )
        )
        shutil.rmtree(session_dir, ignore_errors=True)
    return results


@dataclass
class Summary:
    """Median of each metric per (label, scenario)."""

    label: str
    scenario: str
    runs: int
    failed_runs: int
    wall_s: float
    cpu_s: float
    peak_child_rss_mib: float
    hits: float
    misses: float
    hit_ratio: float | None = field(default=None)


@dataclass(frozen=True)
class _SummaryKey:
    label: str
    scenario: str


def summarize(results: Iterable[ScenarioResult]) -> list[Summary]:
    """Collapse runs into medians, keeping scenario order stable."""
    grouped: dict[_SummaryKey, list[ScenarioResult]] = {}
    for result in results:
        key = _SummaryKey(label=result.label, scenario=result.scenario)
        grouped.setdefault(key, []).append(result)
    summaries = []
    for key, rows in grouped.items():
        label, scenario = key.label, key.scenario
        hits = statistics.median(r.hits for r in rows)
        misses = statistics.median(r.misses for r in rows)
        cacheable = hits + misses
        summaries.append(
            Summary(
                label=label,
                scenario=scenario,
                runs=len(rows),
                failed_runs=sum(1 for r in rows if r.exit_code != 0),
                wall_s=round(statistics.median(r.wall_s for r in rows), 2),
                cpu_s=round(
                    statistics.median(r.cpu_user_s + r.cpu_sys_s for r in rows), 2
                ),
                peak_child_rss_mib=max(r.peak_child_rss_mib for r in rows),
                hits=hits,
                misses=misses,
                hit_ratio=None if cacheable == 0 else round(hits / cacheable, 3),
            )
        )
    order = {name: i for i, name in enumerate(SCENARIOS)}
    summaries.sort(key=lambda s: (order.get(s.scenario, 99), s.label))
    return summaries


def render_markdown(summaries: Sequence[Summary], verdict: LoadVerdict) -> str:
    """A table with one row per scenario and one column group per binary."""
    note = "quiet" if verdict.quiet else "BUSY -- numbers are indicative only"
    lines = [
        f"Host: {verdict.cpus} CPUs, 1-min load {verdict.load_1m:.1f} "
        f"({verdict.per_cpu:.2f}/CPU, limit {verdict.max_load_per_cpu}) -- {note}",
        "",
        "| Scenario | Binary | Runs (failed) | Wall s | Front-door CPU s | Front-door peak RSS MiB "
        "| Hits | Misses | Hit ratio |",
        "|---|---|---|---|---|---|---|---|---|",
    ]
    for s in summaries:
        ratio = "-" if s.hit_ratio is None else f"{s.hit_ratio:.0%}"
        lines.append(
            f"| {s.scenario} | {s.label} | {s.runs} ({s.failed_runs}) | {s.wall_s} "
            f"| {s.cpu_s} | {s.peak_child_rss_mib} | {s.hits:g} | {s.misses:g} "
            f"| {ratio} |"
        )
    return "\n".join(lines) + "\n"


class CliArgs(NamedTuple):
    baseline: str
    candidate: str
    package: str
    runs: int
    work_dir: Path | None
    out_json: Path
    out_md: Path
    max_load_per_cpu: float
    min_free_gib: float
    allow_busy: bool


def parse_args(argv: Sequence[str] | None = None) -> CliArgs:
    """Command-line interface."""
    parser = argparse.ArgumentParser(description=(__doc__ or "").split("\n\n")[0])
    parser.add_argument("--baseline", required=True, help="baseline soldr binary")
    parser.add_argument("--candidate", required=True, help="candidate soldr binary")
    parser.add_argument("--package", default="soldr-core")
    parser.add_argument("--runs", type=int, default=2)
    parser.add_argument("--work-dir", type=Path, default=None)
    parser.add_argument("--out-json", type=Path, required=True)
    parser.add_argument("--out-md", type=Path, required=True)
    parser.add_argument(
        "--max-load-per-cpu", type=float, default=DEFAULT_MAX_LOAD_PER_CPU
    )
    parser.add_argument("--min-free-gib", type=float, default=DEFAULT_MIN_FREE_GIB)
    parser.add_argument(
        "--allow-busy",
        action="store_true",
        help="run on a busy host anyway; the report is marked BUSY",
    )
    raw = parser.parse_args(argv)
    return CliArgs(
        baseline=raw.baseline,
        candidate=raw.candidate,
        package=raw.package,
        runs=raw.runs,
        work_dir=raw.work_dir,
        out_json=raw.out_json,
        out_md=raw.out_md,
        max_load_per_cpu=raw.max_load_per_cpu,
        min_free_gib=raw.min_free_gib,
        allow_busy=raw.allow_busy,
    )


def main(
    argv: Sequence[str] | None = None,
    *,
    loadavg: Callable[[], Sequence[float]] | None = None,
    cpu_count: Callable[[], int | None] | None = None,
    free_space: Callable[[Path], float] = free_gib,
) -> int:
    """Entry point. The host probes are injectable for tests; None means the real one."""
    args = parse_args(argv)
    if args.runs < 1:
        print("fleet_bench: --runs must be at least 1", file=sys.stderr)
        return 2
    verdict = load_verdict(args.max_load_per_cpu, loadavg, cpu_count)
    if not verdict.quiet:
        message = (
            f"fleet_bench: host is busy: load {verdict.load_1m:.1f} on "
            f"{verdict.cpus} CPUs = {verdict.per_cpu:.2f}/CPU "
            f"(limit {verdict.max_load_per_cpu})"
        )
        if not args.allow_busy:
            print(
                message + "; refusing (pass --allow-busy to run anyway)",
                file=sys.stderr,
            )
            return 3
        print(message + "; continuing because --allow-busy was given", file=sys.stderr)
    probe = args.work_dir or Path(tempfile.gettempdir())
    free = free_space(probe)
    if free < args.min_free_gib:
        print(
            f"fleet_bench: only {free:.1f} GiB free under {probe} "
            f"(need {args.min_free_gib}); refusing",
            file=sys.stderr,
        )
        return 4
    binaries = {"baseline": args.baseline, "candidate": args.candidate}
    work_dir = Path(tempfile.mkdtemp(prefix="fleet-bench-", dir=args.work_dir))
    log_dir = args.out_json.parent / (args.out_json.stem + "-logs")
    log_dir.mkdir(parents=True, exist_ok=True)
    results: list[ScenarioResult] = []
    try:
        for slot in interleaved_sessions(list(binaries), args.runs):
            print(f"fleet_bench: {slot.label} run {slot.run}", file=sys.stderr)
            results.extend(
                run_session(
                    label=slot.label,
                    run=slot.run,
                    soldr=binaries[slot.label],
                    package=args.package,
                    work_dir=work_dir,
                    log_dir=log_dir,
                )
            )
    finally:
        shutil.rmtree(work_dir, ignore_errors=True)
    summaries = summarize(results)
    end_verdict = load_verdict(args.max_load_per_cpu)
    payload = {
        "schema_version": 1,
        "binaries": binaries,
        "package": args.package,
        "load_start": asdict(verdict),
        "load_end": asdict(end_verdict),
        "quiet": verdict.quiet and end_verdict.quiet,
        "results": [asdict(r) for r in results],
        "summary": [asdict(s) for s in summaries],
    }
    args.out_json.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
    args.out_md.write_text(render_markdown(summaries, verdict), encoding="utf-8")
    print(args.out_md.read_text(encoding="utf-8"))
    return 1 if any(r.exit_code != 0 for r in results) else 0


if __name__ == "__main__":
    sys.exit(main())
