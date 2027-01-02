#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.10"
# dependencies = []
# ///
"""Parent-cache (worktree-cache-sharing) benchmark -- issue #352.

Runs locally (CLI) and in CI (same script). Three timed builds:

  A) Build the source repo cold -> populates the isolated zccache root.
  B) Build a sibling git worktree at the same HEAD with
     ZCCACHE_PATH_REMAP=auto. Should hit the parent cache populated by A.
  C) Build the same sibling worktree with SOLDR_PATH_REMAP=off and a fresh
     target/. No remap -> no parent-cache sharing -> full cold-build cost.

Speedup ratio = C / B. Script exits non-zero if ratio < threshold.

soldr#4632: stage B runs once per sibling target-dir layout (``--layouts
in-tree,external``), each in its own fresh worktree, and reports the build's
cache hits and misses (parsed by bench/hit_counts.py). ``--hit-floor
LAYOUT=FRACTION`` fails the run when that sibling hits below the floor and names
the missed crates. ``--no-control`` skips stage C and the ratio gate, which is
how the nightly soldr-on-soldr run measures the second worktree.

Build output streams to stdout with hh:mm:ss timestamps so slow steps are
visible mid-run. Final summary is a markdown table that pastes cleanly
into issue / PR comments.

Usage:
    bench/parent_cache_bench.py                          # build current repo
    bench/parent_cache_bench.py --target zccache         # clone + build zccache
    bench/parent_cache_bench.py --target repo:URL        # clone + build arbitrary repo
    bench/parent_cache_bench.py --threshold 10           # require 10x speedup
    bench/parent_cache_bench.py --keep                   # keep tmp dirs on exit
    THRESHOLD=8 bench/parent_cache_bench.py              # threshold via env
    bench/parent_cache_bench.py --no-control --layouts in-tree,external \
        --hit-floor in-tree=0.95 --json-out out.json     # the nightly shape

Targets:
    self      Build the current checkout. Lightweight. Default.
    zccache   git-clone https://github.com/zackees/zccache into a tempdir;
              use that as the source repo. Adds clone time (~10-30s) but
              gives a large, real-world build where compile time dominates
              cargo orchestration -- what you want for measuring the
              parent-cache speedup.
    repo:URL  Same as zccache but with an arbitrary repo URL.

Requires: python>=3.10, git, soldr on PATH. uv to launch the script.
"""

from __future__ import annotations

import argparse
import asyncio
import contextlib
import json
import os
import shutil
import sys
import time
from collections.abc import Iterable, Mapping
from dataclasses import dataclass
from datetime import datetime
from enum import Enum
from pathlib import Path
from typing import NamedTuple

# Use typed async tool clients without an installed Python dependency.
_REPO_ROOT = Path(__file__).resolve().parents[1]
for _bootstrap_dir in (
    _REPO_ROOT / "src",
    _REPO_ROOT / "ci",
    Path(__file__).resolve().parent,
):
    if str(_bootstrap_dir) not in sys.path:
        sys.path.insert(0, str(_bootstrap_dir))  # pyright: ignore[reportSysPathMutation]

from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncBenchClient,
    AsyncBenchError,
    AsyncCommandStream,
    AsyncGitClient,
    AsyncGitError,
    AsyncGitOptions,
    AsyncHostProbeClient,
    CloneUrl,
    EnvOverride,
    OutputLimits,
    OutputStream,
    ProbeDeadline,
    ProcessStatSample,
    Revision,
    TerminationReason,
)
from hit_counts import (  # noqa: E402  # pylint: disable=wrong-import-position
    SampleCounts,
    parse_log,
)

from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

ZCCACHE_REPO_URL = "https://github.com/zackees/zccache"
DEFAULT_THRESHOLD = 5.0
# Sibling target-dir layouts (soldr#4632): "in-tree" builds B with its own
# <worktree>/target; "external" gives B a CARGO_TARGET_DIR outside the worktree,
# as bosn, Docker and ci/perf_local.py do.
LAYOUTS = ("in-tree", "external")

# Scratch directories live under ~/.soldr/bench/ rather than %TEMP%
# so users can add a single Defender (or other AV) exclusion that covers
# every bench run. Random suffix avoids collisions between concurrent runs.
SOLDR_BENCH_ROOT = Path.home() / ".soldr" / "bench"

# Variables that select a compile store or session other than the one under
# SOLDR_CACHE_DIR. A Forge runner exports its persistent store this way, which
# turned stage A warm (soldr#5220). Keep in step with
# measure::clear_inherited_cache_env in perf/lib/common.sh.
INHERITED_CACHE_KEYS = (
    EnvKey.ZCCACHE_CACHE_DIR,
    EnvKey.ZCCACHE_SHARED_DIR,
    EnvKey.ZCCACHE_SESSION_ID,
    EnvKey.ZCCACHE_SCOPE,
    EnvKey.FORGE_NODE_CACHE,
    EnvKey.SOLDR_FORGE_NODE_CACHE_DIR,
    EnvKey.SOLDR_MANAGED_ZCCACHE_CACHE_DIR,
    EnvKey.SOLDR_ZCCACHE_PRIVATE,
    EnvKey.SOLDR_SCOPE,
)


@dataclass
class BuildResult:
    label: str
    seconds: float
    counts: SampleCounts | None = None

    @property
    def hit_rate(self) -> float | None:
        """Hits over decided compiles, or None without a cache summary."""
        if self.counts is None or self.counts.hits is None:
            return None
        decided = self.counts.hits + (self.counts.misses or 0)
        return self.counts.hits / decided if decided else None


@dataclass(frozen=True)
class HitFloor:
    """The lowest hit rate one sibling layout may report."""

    layout: str
    fraction: float


def parse_hit_floors(specs: list[str]) -> list[HitFloor]:
    """Parse repeated ``LAYOUT=FRACTION`` hit-rate floors (last one wins)."""
    floors: list[HitFloor] = []
    for spec in specs:
        layout, sep, value = spec.partition("=")
        if not sep or layout not in LAYOUTS:
            raise ValueError(
                f"--hit-floor {spec!r}: expected <{'|'.join(LAYOUTS)}>=<0..1>"
            )
        fraction = float(value)
        if not 0.0 <= fraction <= 1.0:
            raise ValueError(f"--hit-floor {spec!r}: fraction must be within 0..1")
        floors = [f for f in floors if f.layout != layout]
        floors.append(HitFloor(layout, fraction))
    return floors


def check_hit_floors(
    siblings: dict[str, BuildResult], floors: list[HitFloor]
) -> list[str]:
    """One failure per layout whose sibling build hit below its floor."""
    errors: list[str] = []
    for hit_floor in floors:
        layout, floor = hit_floor.layout, hit_floor.fraction
        result = siblings.get(layout)
        if result is None:
            errors.append(f"{layout}: hit floor set but the layout was not built")
            continue
        rate = result.hit_rate
        if rate is None:
            errors.append(
                f"{layout}: no `soldr: cache N HIT, M MISS` summary in the build log"
            )
            continue
        if rate < floor:
            counts = result.counts
            assert counts is not None
            missed = ", ".join(counts.missed_crates[:20])
            more = len(counts.missed_crates) - 20
            errors.append(
                f"{layout}: hit rate {rate:.1%} ({counts.hits} HIT, {counts.misses} "
                f"MISS) is below the {floor:.1%} floor; missed {missed}"
                + (f" and {more} more" if more > 0 else "")
            )
    return errors


def sibling_json(layout: str, result: BuildResult) -> dict:
    counts = result.counts
    return {
        "layout": layout,
        "wall_seconds": round(result.seconds, 3),
        "hits": counts.hits if counts else None,
        "misses": counts.misses if counts else None,
        "missed_crates": counts.missed_crates if counts else None,
        "hit_rate": result.hit_rate,
    }


class _CliArgs(NamedTuple):
    target: str
    threshold: float
    keep: bool
    stall_profile_seconds: int
    layouts: str
    hit_floor: list[str]
    hit_floors: str
    control: bool
    json_out: str | None
    no_control: bool


@dataclass(frozen=True)
class BenchShape:
    """What stage B builds and gates, and whether the stage C control runs."""

    layouts: str
    hit_floors: str
    control: bool


# soldr#4632: both layouts, no control, and a floor on the in-tree sibling only.
NIGHTLY_SHAPE = BenchShape("in-tree,external", "in-tree=0.95", control=False)


def parse_args(argv: list[str] | None = None) -> _CliArgs:
    parser = argparse.ArgumentParser(
        description="Parent-cache benchmark for soldr issue #352",
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog=__doc__,
    )
    parser.add_argument(
        "--target",
        default="self",
        help="Build target: 'self', 'zccache', or 'repo:URL'.",
    )
    parser.add_argument(
        "--threshold",
        type=float,
        default=float(_env.get(EnvKey.THRESHOLD, DEFAULT_THRESHOLD)),
        help=f"Minimum speedup ratio to pass (default {DEFAULT_THRESHOLD}).",
    )
    parser.add_argument(
        "--keep",
        action="store_true",
        help="Don't delete scratch directories on exit.",
    )
    parser.add_argument(
        "--stall-profile-seconds",
        type=int,
        default=int(_env.get(EnvKey.STALL_PROFILE_SECONDS, 600)),
        help=(
            "Once a stage has been running this long without finishing, start "
            "snapshotting process CPU/memory/IO every 30s so it's possible to "
            "diagnose what's stalling. Default 600 (10 min). Pass 0 to disable."
        ),
    )
    parser.add_argument(
        "--layouts",
        default="in-tree",
        help=(
            "Comma-separated sibling target-dir layouts to build B with: "
            f"{', '.join(LAYOUTS)} (default in-tree). Each gets its own fresh "
            "sibling worktree (soldr#4632)."
        ),
    )
    parser.add_argument(
        "--hit-floor",
        action="append",
        default=[],
        metavar="LAYOUT=FRACTION",
        help=(
            "Fail when that layout's sibling build hits below FRACTION (0..1). "
            "Repeatable."
        ),
    )
    parser.add_argument(
        "--hit-floors",
        default="",
        metavar="LAYOUT=FRACTION[,...]",
        help="Comma-separated --hit-floor values; empty adds none.",
    )
    parser.add_argument(
        "--control",
        action=argparse.BooleanOptionalAction,
        default=True,
        help=(
            "Run stage C (the no-remap cold control) and the speedup-ratio "
            "gate; --no-control skips both."
        ),
    )
    parser.add_argument(
        "--skip-control",
        default=False,
        type=_env.flag_value,
        metavar="BOOL",
        help="The workflow's no_control input; true is the same as --no-control.",
    )
    parser.add_argument(
        "--schedule",
        default="",
        metavar="CRON",
        help="Cron line of a scheduled run; nonempty selects the nightly shape.",
    )
    parser.add_argument(
        "--json-out",
        default=None,
        help="Write the stage timings and sibling hit counts as JSON here.",
    )
    raw = parser.parse_args(argv)
    control = raw.control and not raw.skip_control
    requested = BenchShape(raw.layouts, raw.hit_floors, control)
    shape = NIGHTLY_SHAPE if raw.schedule else requested
    raw.hit_floor += [s for s in shape.hit_floors.split(",") if s]
    return _CliArgs(
        target=raw.target,
        threshold=raw.threshold,
        keep=raw.keep,
        stall_profile_seconds=raw.stall_profile_seconds,
        layouts=shape.layouts,
        hit_floor=raw.hit_floor,
        hit_floors=shape.hit_floors,
        control=shape.control,
        json_out=raw.json_out,
        no_control=not shape.control,
    )


class BenchTargetKind(Enum):
    SELF = "self"
    ZCCACHE = "zccache"
    REPO = "repo"


@dataclass(frozen=True)
class BenchTarget:
    kind: BenchTargetKind
    clone_url: str | None


class WorktreeLayout(Enum):
    IN_TREE = "in-tree"
    EXTERNAL = "external"


# stringly: edge
def _is_windows() -> bool:
    return sys.platform == "win32"


def parse_worktree_layout(raw: str | WorktreeLayout) -> WorktreeLayout:
    if isinstance(raw, WorktreeLayout):
        return raw
    if raw == "external":
        return WorktreeLayout.EXTERNAL
    if raw == "in-tree":
        return WorktreeLayout.IN_TREE
    raise ValueError(f"unknown worktree layout: {raw!r}")


def parse_bench_target(target: str) -> BenchTarget:
    """Return the parsed target kind and clone URL (None for self)."""
    if target == "self":
        return BenchTarget(BenchTargetKind.SELF, None)
    if target == "zccache":
        return BenchTarget(BenchTargetKind.ZCCACHE, ZCCACHE_REPO_URL)
    if target.startswith("repo:"):
        url = target[len("repo:") :]
        if not url:
            print(
                "error: --target repo: requires a URL after the colon", file=sys.stderr
            )
            sys.exit(2)
        return BenchTarget(BenchTargetKind.REPO, url)
    print(
        f"error: unknown --target '{target}' (expected self, zccache, or repo:URL)",
        file=sys.stderr,
    )
    sys.exit(2)


def resolve_target(target: str) -> str | None:
    """Return the clone URL for non-self targets, None for self."""
    return parse_bench_target(target).clone_url


class _StageCommandError(Exception):
    """Non-zero or abnormal exit from one streamed benchmark command."""

    def __init__(self, returncode: int, command: str) -> None:
        self.returncode = returncode
        self.command = command
        super().__init__(f"command failed (rc={returncode}): {command}")


async def _defender_exclusion_paths(
    probe: AsyncHostProbeClient,
) -> list[str] | None:
    """Return Defender's current exclusion paths, or None if unavailable.

    Quietly returns None if we're not on Windows, PowerShell isn't on PATH,
    Defender isn't installed, or the user lacks permission to query it.
    Failure here is informational only -- it should never break the bench.
    """
    if not _is_windows():
        return None
    if shutil.which("powershell") is None:
        return None
    paths = await probe.defender_exclusions(deadline_secs=10.0)
    return list(paths) if paths is not None else None


async def _warn_if_no_defender_exclusion(
    path: Path, probe: AsyncHostProbeClient
) -> None:
    """Print a one-line warning if Defender's exclusion list doesn't cover path."""
    exclusions = await _defender_exclusion_paths(probe)
    if exclusions is None:
        return  # silent: not on Windows, or query failed
    needle = str(path).lower()
    covered = any(needle.startswith(excl.lower()) for excl in exclusions)
    if not covered:
        script = Path(__file__).parent / "add_defender_exclusions.ps1"
        print(
            f"WARNING: {path} is not in Windows Defender's exclusion list.\n"
            f"  Defender real-time scanning of fresh cache writes can add 10+ minutes\n"
            f"  to cold builds on Windows. Run once as administrator to fix:\n"
            f"      powershell -ExecutionPolicy Bypass -File {script}\n",
            file=sys.stderr,
        )


def preflight(target: str) -> None:
    """Bail with a clear message if the environment is missing pieces."""
    if shutil.which("git") is None:
        print("error: git not on PATH", file=sys.stderr)
        sys.exit(2)
    if shutil.which("soldr") is None:
        print(
            "error: soldr not on PATH. Install soldr or add it to PATH first.",
            file=sys.stderr,
        )
        sys.exit(2)
    if parse_bench_target(target).kind is BenchTargetKind.SELF:
        cwd = Path.cwd()
        if not (cwd / ".git").exists():
            print(
                "error: --target self must run from a git repo root "
                "(no .git found in cwd)",
                file=sys.stderr,
            )
            sys.exit(2)


def _emit_labeled_line(label: str, line: str, captured: list[str]) -> None:
    captured.append(line)
    stamp = datetime.now().strftime("%H:%M:%S")
    print(f"[{stamp}] [{label}] {line}", flush=True)


async def _drain_labeled_stream(
    label: str,
    stream: AsyncCommandStream,
    command_desc: str,
) -> list[str]:
    """Drain an ``AsyncCommandStream``, timestamping stdout+stderr lines."""
    captured: list[str] = []
    buffers: dict[OutputStream, str] = {
        OutputStream.STDOUT: "",
        OutputStream.STDERR: "",
    }
    async with stream:
        async for chunk in stream:
            text = buffers[chunk.stream] + chunk.data.decode("utf-8", errors="replace")
            parts = text.splitlines(keepends=True)
            remainder = ""
            for part in parts:
                if part.endswith(("\n", "\r")):
                    _emit_labeled_line(label, part.rstrip("\r\n"), captured)
                else:
                    remainder = part
            buffers[chunk.stream] = remainder
        outcome = await stream.finish()
    for pending in buffers.values():
        if pending:
            _emit_labeled_line(label, pending.rstrip("\r\n"), captured)
    if outcome.reason is not TerminationReason.COMPLETED or outcome.returncode != 0:
        rc = outcome.returncode if outcome.returncode is not None else 1
        raise _StageCommandError(rc, command_desc)
    return captured


@dataclass(frozen=True)
class ProcessCpu:
    """Cumulative CPU seconds of one process id."""

    pid: int
    cpu_seconds: float


@dataclass(frozen=True)
class ProcessCpuTimes:
    """Cumulative CPU time per pid at one snapshot."""

    samples: tuple[ProcessCpu, ...] = ()

    def cpu_for(self, pid: int) -> float | None:
        for sample in self.samples:
            if sample.pid == pid:
                return sample.cpu_seconds
        return None


@dataclass(frozen=True)
class _ProcessDeltaRow:
    """One process snapshot paired with its CPU delta over the stall interval."""

    delta: float
    sample: ProcessStatSample


async def _capture_process_snapshot(
    label: str,
    elapsed_seconds: float,
    previous_cpu_times: ProcessCpuTimes,
    probe: AsyncHostProbeClient,
) -> ProcessCpuTimes:
    """Print top-N processes by CPU-time delta since the last snapshot.

    Best-effort: returns the previous map unchanged on any failure.
    Windows-only; macOS/Linux callers should never reach here.
    """
    try:
        samples = await probe.process_cpu_snapshot(deadline_secs=20.0)
        if not samples:
            return previous_cpu_times
        current: list[ProcessCpu] = []
        rows: list[_ProcessDeltaRow] = []
        for sample in samples:
            current.append(ProcessCpu(sample.pid, sample.cpu_seconds))
            before = previous_cpu_times.cpu_for(sample.pid)
            delta = sample.cpu_seconds - (
                sample.cpu_seconds if before is None else before
            )
            rows.append(_ProcessDeltaRow(delta=delta, sample=sample))
        rows.sort(key=lambda r: r.delta, reverse=True)
        stamp = datetime.now().strftime("%H:%M:%S")
        print(
            f"[{stamp}] [profile-{label}] STALL DETECTED at elapsed={elapsed_seconds:.0f}s; "
            f"top processes by CPU-time delta this 30s window:",
            flush=True,
        )
        for row in rows[:8]:
            item = row.sample
            mem_mb = item.working_set_bytes // 1_048_576
            print(
                f"[{stamp}] [profile-{label}] "
                f"{item.name:30s} pid={item.pid:6d} cpu+={row.delta:7.2f}s "
                f"mem={mem_mb:5d}MB handles={item.handles}",
                flush=True,
            )
        return ProcessCpuTimes(tuple(current))
    except (AsyncBenchError, OSError, ValueError) as exc:
        print(f"[profile-{label}] snapshot failed: {exc}", flush=True)
        return previous_cpu_times


async def _stall_profiler(
    label: str,
    start_time: float,
    stop_event: asyncio.Event,
    threshold_seconds: int,
    probe: AsyncHostProbeClient,
    interval_seconds: int = 30,
) -> None:
    """Async watchdog: snapshots process activity once a stage stalls."""
    if not _is_windows() or threshold_seconds <= 0:
        return
    cpu_times = ProcessCpuTimes()
    while not stop_event.is_set():
        elapsed = time.monotonic() - start_time
        if elapsed >= threshold_seconds:
            cpu_times = await _capture_process_snapshot(
                label, elapsed, cpu_times, probe
            )
        try:
            await asyncio.wait_for(stop_event.wait(), timeout=interval_seconds)
            break
        except asyncio.TimeoutError:
            continue


async def time_build(
    label: str,
    cwd: Path,
    bench_client: AsyncBenchClient,
    probe: AsyncHostProbeClient,
    values: Mapping[EnvKey, str] | None = None,
    remove: Iterable[EnvKey] = (),
    stall_profile_seconds: int = 600,
) -> BuildResult:
    """Time a soldr-wrapped cargo workspace release build."""
    env_overrides: list[EnvOverride] = [EnvOverride(key, None) for key in remove]
    if values:
        env_overrides.extend(EnvOverride(key, val) for key, val in values.items())
    start = time.monotonic()
    stop_event = asyncio.Event()
    profiler: asyncio.Task[None] | None = None
    if _is_windows() and stall_profile_seconds > 0:
        profiler = asyncio.create_task(
            _stall_profiler(label, start, stop_event, stall_profile_seconds, probe)
        )
    try:
        stream = await bench_client.stream_workspace_release_build(
            cwd, env_overrides=env_overrides
        )
        lines = await _drain_labeled_stream(
            label, stream, "soldr cargo build --workspace --release"
        )
    finally:
        stop_event.set()
        if profiler is not None:
            with contextlib.suppress(asyncio.CancelledError):
                await profiler
    end = time.monotonic()
    return BuildResult(
        label=label, seconds=end - start, counts=parse_log("\n".join(lines))
    )


def render_table(
    target: str,
    target_url: str | None,
    a: BuildResult,
    siblings: dict[str, BuildResult],
    c: BuildResult | None,
    ratio: float | None,
    threshold: float,
) -> str:
    lines = [
        "==========================================================",
        "                  PARENT CACHE BENCHMARK",
        "==========================================================",
        "",
        f"target: {target}" + (f" ({target_url})" if target_url else ""),
        "",
        "| Stage                                                   | Wall seconds | Hits / misses |",
        "|---------------------------------------------------------|--------------|---------------|",
        f"| A: worktree A populate (cold)                           | {a.seconds:12.2f} | {_counts_cell(a):>13} |",
    ]
    for layout, result in siblings.items():
        stage = f"B: sibling worktree, {layout} target dir, remap auto"
        lines.append(
            f"| {stage:<55} | {result.seconds:12.2f} | {_counts_cell(result):>13} |"
        )
    if c is not None:
        lines.append(
            f"| C: sibling control with SOLDR_PATH_REMAP=off            | {c.seconds:12.2f} | {_counts_cell(c):>13} |"
        )
    lines.append("")
    # Not gated. A --no-control run has no C, so this is its only speedup.
    for layout, result in siblings.items():
        if result.seconds > 0:
            lines.append(
                f"Speedup over cold (A / B, {layout}): "
                f"{a.seconds / result.seconds:.2f}x"
            )
    if ratio is not None:
        lines.append(f"Speedup ratio (C / B): {ratio:.2f}x")
        lines.append(f"Threshold:             {threshold:.2f}x")
        lines.append("")
    return "\n".join(lines)


def _counts_cell(result: BuildResult) -> str:
    counts = result.counts
    if counts is None or counts.hits is None:
        return "n/a"
    return f"{counts.hits} / {counts.misses}"


def append_github_outputs(
    a: BuildResult,
    siblings: dict[str, BuildResult],
    c: BuildResult | None,
    ratio: float | None,
    threshold: float,
) -> None:
    """If running under GitHub Actions, write the standard output files."""
    first = next(iter(siblings.values()))
    out = _env.get(EnvKey.GITHUB_OUTPUT)
    if out:
        with open(out, "a", encoding="utf-8") as fh:
            fh.write(f"a_seconds={a.seconds:.2f}\n")
            fh.write(f"b_seconds={first.seconds:.2f}\n")
            if c is not None:
                fh.write(f"c_seconds={c.seconds:.2f}\n")
            if ratio is not None:
                fh.write(f"ratio={ratio:.2f}\n")
    summary = _env.get(EnvKey.GITHUB_STEP_SUMMARY)
    if summary:
        with open(summary, "a", encoding="utf-8") as fh:
            fh.write("### Parent-cache benchmark (issue #352, soldr#4632)\n\n")
            fh.write("| Stage | Wall seconds | Hits | Misses | Hit rate |\n")
            fh.write("|---|---|---|---|---|\n")
            rows = [("A: worktree A populate (cold)", a)]
            rows += [
                (f"B: sibling, {layout} target dir", result)
                for layout, result in siblings.items()
            ]
            if c is not None:
                rows.append(("C: sibling control `SOLDR_PATH_REMAP=off`", c))
            for name, result in rows:
                counts = result.counts
                rate = result.hit_rate
                fh.write(
                    f"| {name} | `{result.seconds:.2f}` | "
                    f"{counts.hits if counts else 'n/a'} | "
                    f"{counts.misses if counts else 'n/a'} | "
                    f"{'n/a' if rate is None else f'{rate:.1%}'} |\n"
                )
            if ratio is not None:
                fh.write(f"\nSpeedup ratio (C / B): `{ratio:.2f}x`\n\n")
                fh.write(f"Threshold: `{threshold:.2f}x`\n")


def _layouts(spec: str) -> list[str]:
    layouts = [item.strip() for item in spec.split(",") if item.strip()]
    unknown = [item for item in layouts if item not in LAYOUTS]
    if not layouts or unknown:
        raise ValueError(f"--layouts {spec!r}: choose from {', '.join(LAYOUTS)}")
    return layouts


def _sibling_target_dir(layout: str | WorktreeLayout, scratch_root: Path) -> str | None:
    """B's CARGO_TARGET_DIR; None removes it so B uses <worktree>/target."""
    if parse_worktree_layout(layout) is WorktreeLayout.EXTERNAL:
        return str(scratch_root / "target-b-external")
    return None


async def _main_async() -> int:  # noqa: C901
    args = parse_args()
    target_url = resolve_target(args.target)
    try:
        layouts = _layouts(args.layouts)
        floors = parse_hit_floors(args.hit_floor)
    except ValueError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2
    preflight(args.target)

    # Predictable parent so users can add `~/.soldr/bench` once to their
    # antivirus exclusion list and never re-pay the per-run flush penalty
    # we see in Defender real-time scanning of fresh artifact writes.
    SOLDR_BENCH_ROOT.mkdir(parents=True, exist_ok=True)
    stamp = datetime.now().strftime("%Y%m%d-%H%M%S")
    suffix = os.urandom(3).hex()
    scratch_root = SOLDR_BENCH_ROOT / f"parent-cache.{stamp}.{suffix}"
    scratch_root.mkdir(parents=True, exist_ok=False)
    soldr_cache_isolated = scratch_root / "zccache"
    worktrees: list[Path] = []
    cloned_source_root: Path | None = None
    worktree_a = Path.cwd()
    probe = AsyncHostProbeClient()
    bench_client = AsyncBenchClient()

    if _is_windows():
        await _warn_if_no_defender_exclusion(SOLDR_BENCH_ROOT, probe)
        await _warn_if_no_defender_exclusion(Path.home() / ".soldr" / "cache", probe)

    # Force a fresh zccache root so the only cache state in this benchmark
    # comes from worktree A's build. Without this, a cache left over from
    # earlier local builds would mask whether worktree B is hitting the
    # parent cache or its own warm cache.
    for key in INHERITED_CACHE_KEYS:
        _env.unset(key)
    _env.set_value(EnvKey.SOLDR_CACHE_DIR, str(soldr_cache_isolated))

    a: BuildResult | None = None
    siblings: dict[str, BuildResult] = {}
    c: BuildResult | None = None
    ratio: float | None = None
    try:
        # If a non-self target was selected, clone the source into the
        # scratch root and use the clone as worktree A. Otherwise A is
        # whatever git repo the user invoked us from.
        if target_url:
            cloned_source_root = scratch_root / "source"
            print(f"Cloning {target_url} into {cloned_source_root} ...")
            clone_git = AsyncGitClient(
                Path.cwd(),
                AsyncGitOptions(
                    deadline=ProbeDeadline.BATCH,
                    output_limits=OutputLimits(
                        max_stdout_bytes=64 * 1024 * 1024,
                        max_stderr_bytes=64 * 1024 * 1024,
                    ),
                ),
            )
            clone_stream = await clone_git.clone_stream(
                CloneUrl(target_url), cloned_source_root, depth=1
            )
            await _drain_labeled_stream(
                "clone",
                clone_stream,
                f"git clone --depth 1 -- {target_url} {cloned_source_root}",
            )
            worktree_a = cloned_source_root
        else:
            worktree_a = Path.cwd()

        wt_git = AsyncGitClient(
            worktree_a, AsyncGitOptions(deadline=ProbeDeadline.REMOTE)
        )

        print(
            f"=== parent-cache benchmark ({datetime.now().isoformat(timespec='seconds')}) ==="
        )
        print(f"  target:                          {args.target}")
        if target_url:
            print(f"  source URL:                      {target_url}")
        print(f"  threshold:                       {args.threshold:.2f}x")
        print(f"  sibling layouts:                 {', '.join(layouts)}")
        floor_text = ", ".join(f"{f.layout}>={f.fraction:.1%}" for f in floors)
        print(f"  hit floors:                      {floor_text or 'none'}")
        print(f"  SOLDR_CACHE_DIR (isolated):      {soldr_cache_isolated}")
        print(f"  worktree A:                      {worktree_a}")
        print()

        # Stage A: build the source repo cold.
        print("--- Stage A: build worktree A (cold, populate parent cache) ---")
        a = await time_build(
            "A",
            cwd=worktree_a,
            bench_client=bench_client,
            probe=probe,
            stall_profile_seconds=args.stall_profile_seconds,
        )
        print(f"Stage A finished in {a.seconds:.2f}s\n")

        # Stage B: one fresh sibling worktree per target-dir layout.
        for layout in layouts:
            worktree_b = scratch_root / f"worktree-b-{layout}"
            print(f"--- Stage B setup: add sibling worktree ({layout}) at HEAD ---")
            wt_stream = await wt_git.worktree_add_stream(
                worktree_b, ref=Revision("HEAD"), detach=True
            )
            await _drain_labeled_stream(
                "B-setup",
                wt_stream,
                f"git worktree add --detach {worktree_b} HEAD",
            )
            worktrees.append(worktree_b)
            print(f"--- Stage B: build sibling ({layout} target dir, remap auto) ---")
            # Remap pinned on: guards against drift if soldr's default flips.
            values = {EnvKey.ZCCACHE_PATH_REMAP: "auto"}
            target_dir = _sibling_target_dir(layout, scratch_root)
            if target_dir is not None:
                values[EnvKey.CARGO_TARGET_DIR] = target_dir
            siblings[layout] = await time_build(
                f"B-{layout}",
                cwd=worktree_b,
                bench_client=bench_client,
                probe=probe,
                values=values,
                remove=[] if target_dir is not None else [EnvKey.CARGO_TARGET_DIR],
                stall_profile_seconds=args.stall_profile_seconds,
            )
            print(f"Stage B ({layout}) finished in {siblings[layout].seconds:.2f}s\n")

        if not args.no_control:
            # Stage C: control build, no remap, fresh in-tree target/.
            control_tree = worktrees[0]
            shutil.rmtree(control_tree / "target", ignore_errors=True)
            print(
                "--- Stage C: build sibling worktree "
                "(control, SOLDR_PATH_REMAP=off, fresh target/) ---"
            )
            c = await time_build(
                "C-control",
                cwd=control_tree,
                bench_client=bench_client,
                probe=probe,
                values={EnvKey.SOLDR_PATH_REMAP: "off"},
                remove=[EnvKey.CARGO_TARGET_DIR],
                stall_profile_seconds=args.stall_profile_seconds,
            )
            print(f"Stage C finished in {c.seconds:.2f}s\n")
            b = next(iter(siblings.values()))
            ratio = float("inf") if b.seconds <= 0 else c.seconds / b.seconds

        # Flushed: stdout is block-buffered in CI, so the stderr FAIL lines
        # below would otherwise come out ahead of the figures they judge.
        print(
            render_table(
                args.target, target_url, a, siblings, c, ratio, args.threshold
            ),
            flush=True,
        )
        append_github_outputs(a, siblings, c, ratio, args.threshold)
        if args.json_out:
            out = Path(args.json_out)
            out.parent.mkdir(parents=True, exist_ok=True)
            out.write_text(
                json.dumps(
                    {
                        "target": args.target,
                        "a_seconds": round(a.seconds, 3),
                        "siblings": [
                            sibling_json(layout, result)
                            for layout, result in siblings.items()
                        ],
                        "c_seconds": None if c is None else round(c.seconds, 3),
                        "ratio": ratio,
                        "hit_floors": {f.layout: f.fraction for f in floors},
                    },
                    indent=2,
                )
                + "\n",
                encoding="utf-8",
            )

        failures = check_hit_floors(siblings, floors)
        if ratio is not None and ratio != float("inf") and ratio < args.threshold:
            failures.append(
                f"parent-cache speedup {ratio:.2f}x is below threshold "
                f"{args.threshold:.2f}x"
            )
        for failure in failures:
            print(f"FAIL: {failure}", file=sys.stderr)
        if failures:
            return 1
        print("PASS: parent-cache benchmark met every gate")
        return 0
    except _StageCommandError as exc:
        # Report the stages that did finish before naming the one that did not.
        if a is not None:
            print(
                render_table(
                    args.target, target_url, a, siblings, c, ratio, args.threshold
                ),
                flush=True,
            )
        print(
            f"command failed (rc={exc.returncode}): {exc.command}",
            file=sys.stderr,
        )
        return 1
    finally:
        if args.keep:
            print()
            print("kept scratch dirs:")
            print(f"  zccache: {soldr_cache_isolated}")
            for worktree in worktrees:
                print(f"  worktree: {worktree}")
            if cloned_source_root:
                print(f"  cloned source: {cloned_source_root}")
        else:
            # The sibling worktrees are registered against worktree A's repo.
            # Use git worktree remove so its .git/worktrees bookkeeping is
            # cleaned up too.
            cleanup_git = AsyncGitClient(
                worktree_a, AsyncGitOptions(deadline=ProbeDeadline.STANDARD)
            )
            for worktree in worktrees:
                if not worktree.exists():
                    continue
                try:
                    await cleanup_git.worktree_remove(worktree, force=True)
                except (AsyncGitError, OSError):
                    pass
            shutil.rmtree(scratch_root, ignore_errors=True)


def main() -> int:
    return asyncio.run(_main_async())


if __name__ == "__main__":
    sys.exit(main())
