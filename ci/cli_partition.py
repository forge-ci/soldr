"""Measure Soldr compiling itself on Linux. See perf/cli-partition/README.md."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from dataclasses import asdict, dataclass
from enum import Enum
from pathlib import Path
from typing import NamedTuple

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
from soldr import _env  # noqa: E402
from soldr._env import EnvKey  # noqa: E402


@dataclass(frozen=True)
class Unit:
    index: int
    package: str
    target: str
    start: float
    duration: float
    unlocks: list[int]
    metadata_unlocks: list[int]
    frontend: float | None
    codegen: float | None
    link: float | None


@dataclass(frozen=True)
class Report:
    span: float
    work: float
    hits: int | None
    misses: int | None
    units: list[Unit]


def parse_report(html: str, log: str, managed: bool) -> Report:
    """Keep Cargo's two kinds of unlock edges and distinguish missing sections from zero."""
    data = html.split("const UNIT_DATA = ", 1)
    if len(data) != 2:
        raise ValueError("missing Cargo UNIT_DATA")
    rows, _ = json.JSONDecoder().raw_decode(data[1])
    units: list[Unit] = []
    for row in rows:
        phases: dict[str, float] = {}
        for key, interval in row["sections"] or []:
            phases[key] = phases.get(key, 0.0) + max(
                0.0, interval["end"] - interval["start"]
            )
        units.append(
            Unit(
                row["i"],
                row["name"],
                row["target"].strip(),
                row["start"],
                row["duration"],
                row["unblocked_units"],
                row["unblocked_rmeta_units"],
                phases.get("frontend"),
                phases.get("codegen"),
                phases.get("link"),
            )
        )
    if not units:
        raise ValueError("no rebuilt units")
    stats = re.search(r"soldr: cache (\d+) HIT, (\d+) MISS", log)
    if managed != bool(stats):
        raise ValueError("unexpected cache state or missing cache summary")
    end = max(u.start + u.duration for u in units)
    return Report(
        end - min(u.start for u in units),
        sum(u.duration for u in units),
        int(stats[1]) if stats else None,
        int(stats[2]) if stats else None,
        units,
    )


class _CargoMessageReason(Enum):
    COMPILER_ARTIFACT = "compiler-artifact"
    OTHER = "other"


class _JournalOutcome(Enum):
    HIT = "hit"
    MISS = "miss"
    OTHER = "other"


def parse_cargo_message_reason(raw: object) -> _CargoMessageReason:
    if raw == "compiler-artifact":
        return _CargoMessageReason.COMPILER_ARTIFACT
    return _CargoMessageReason.OTHER


def parse_journal_outcome(raw: object) -> _JournalOutcome:
    if raw == "hit":
        return _JournalOutcome.HIT
    if raw == "miss":
        return _JournalOutcome.MISS
    return _JournalOutcome.OTHER


def verify_rebuild(log: str, target: Path) -> int:
    """A new Cargo target must produce every output, even on a Soldr hit."""
    count = 0
    for line in log.splitlines():
        if not line.startswith("{"):
            continue
        message = json.loads(line)
        if (
            parse_cargo_message_reason(message.get("reason"))
            is not _CargoMessageReason.COMPILER_ARTIFACT
        ):
            continue
        if message["fresh"]:
            raise ValueError(
                f"unexpected fresh artifact for {message['target']['name']}"
            )
        if any(
            not Path(path).resolve().is_relative_to(target)
            for path in message["filenames"]
        ):
            raise ValueError("artifact outside selected target")
        count += 1
    if not count:
        raise ValueError("missing artifacts")
    return count


def verify_cold_journal(history: Path, hits: int | None, misses: int | None) -> None:
    """Native objects can hit on their second compilation within a cold build."""
    journals = list(history.rglob("compile_journal.jsonl"))
    if len(journals) != 1:
        raise ValueError("expected exactly one archived journal in the private root")
    seen: set[str] = set()
    hit_count = miss_count = 0
    with journals[0].open() as stream:
        for line in stream:
            event = json.loads(line)
            key = event.get("context_key")
            outcome = parse_journal_outcome(event["outcome"])
            if outcome is _JournalOutcome.MISS:
                miss_count += 1
                if key:
                    seen.add(key)
            elif outcome is _JournalOutcome.HIT:
                if key not in seen:
                    raise ValueError("unexplained cache hit without a preceding miss")
                hit_count += 1
    if not miss_count or (hit_count, miss_count) != (hits, misses):
        raise ValueError("journal disagrees with cold build cache summary")


def output(*args: str) -> str:
    with tempfile.TemporaryFile(mode="w+") as out:
        subprocess.run(args, stdout=out, timeout=60, check=True)
        out.seek(0)
        return out.read().strip()


@dataclass(frozen=True)
class Settings:
    CARGO_INCREMENTAL: str
    CARGO_BUILD_JOBS: str
    SOLDR_JOBS: str
    RUSTFLAGS: str
    CARGO_ENCODED_RUSTFLAGS: str
    SOLDR_CACHE_DIR: str
    config_sha256: str | None


def settings_snapshot() -> Settings:
    config = Path(".cargo/config.toml")
    return Settings(
        _env.require(EnvKey.CARGO_INCREMENTAL),
        _env.get(EnvKey.CARGO_BUILD_JOBS, "<default>"),
        _env.get(EnvKey.SOLDR_JOBS, "<default>"),
        _env.get(EnvKey.RUSTFLAGS, "<default>"),
        _env.get(EnvKey.CARGO_ENCODED_RUSTFLAGS, "<default>"),
        _env.get(EnvKey.SOLDR_CACHE_DIR, "<default>"),
        hashlib.sha256(config.read_bytes()).hexdigest() if config.exists() else None,
    )


@dataclass(frozen=True)
class Sample:
    revision: str
    command: list[str]
    soldr: str
    compiler: str
    cpu: str
    logical_cpus: int
    ram_kib: int
    load: float
    settings: Settings
    wall: float
    max_child_rss_kib: int
    cpu_seconds: float
    report: Report
    verified_artifacts: int | None


class _CliArgs(NamedTuple):
    revision: str
    destination: Path
    empty_target: bool
    cold_cache: bool
    target_root: Path
    managed: bool
    expect: str
    args: list[str]


def _parse_cli_args(parser: argparse.ArgumentParser) -> _CliArgs:
    raw = parser.parse_args()
    if (
        not isinstance(raw.revision, str)
        or not isinstance(raw.destination, Path)
        or not isinstance(raw.empty_target, bool)
        or not isinstance(raw.cold_cache, bool)
        or not isinstance(raw.target_root, Path)
        or not isinstance(raw.managed, bool)
        or not isinstance(raw.expect, str)
        or not all(isinstance(item, str) for item in raw.args)
    ):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(
        revision=raw.revision,
        destination=raw.destination,
        empty_target=raw.empty_target,
        cold_cache=raw.cold_cache,
        target_root=raw.target_root,
        managed=raw.managed,
        expect=raw.expect,
        args=raw.args,
    )


def prepare_target(opts: _CliArgs) -> Path:
    target = opts.target_root.resolve()
    if opts.empty_target and target.exists():
        raise ValueError("expected a new target directory")
    if opts.cold_cache:
        if not opts.empty_target:
            raise ValueError("cold-cache requires empty-target")
        if Path(_env.require(EnvKey.SOLDR_CACHE_DIR)).exists():
            raise ValueError("expected a new Soldr cache directory")
    _env.set_value(EnvKey.SOLDR_COOK_AUTO_HYDRATE, "0")
    _env.set_value(EnvKey.CARGO_TARGET_DIR, str(target))
    _env.set_value(EnvKey.CARGO_INCREMENTAL, "0")
    return target


def main() -> None:
    import resource

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("revision", help="source SHA of the disposable archive")
    parser.add_argument("destination", type=Path)
    parser.add_argument("--empty-target", action="store_true")
    parser.add_argument("--cold-cache", action="store_true")
    parser.add_argument("--target-root", type=Path, default=Path("target"))
    # Older benchmark drivers still pass this flag. All builds use the managed cache.
    parser.add_argument("--managed", action="store_true", help=argparse.SUPPRESS)
    parser.add_argument("--expect", default="soldr-cli")
    parser.add_argument("args", nargs=argparse.REMAINDER)
    opts = _parse_cli_args(parser)
    dest: Path = opts.destination
    dest.mkdir(parents=True)
    target = prepare_target(opts)
    binary = shutil.which("soldr")
    if not binary:
        raise RuntimeError("soldr missing")
    import asyncio

    sys.path.insert(0, str(Path(__file__).resolve().parent))  # pyright: ignore[reportSysPathMutation]
    from _tools import (
        AsyncSoldrClient,
        AsyncSoldrOptions,
        SoldrRustcVerboseVersionRequest,
        SoldrVersionRequest,
        parse_cli_partition_cargo_request,
    )

    soldr_client = AsyncSoldrClient(AsyncSoldrOptions(program=binary))
    cargo_req = parse_cli_partition_cargo_request(
        opts.args, empty_target=opts.empty_target
    )
    cmd = list(soldr_client.manifest.render(cargo_req).argv)
    timing = target / "cargo-timings/cargo-timing.html"
    previous = timing.stat().st_mtime_ns if timing.exists() else None
    log = dest / "build.log"
    load = os.getloadavg()[0]
    stdout = dest / "cargo.stdout"
    start = time.monotonic()
    asyncio.run(
        soldr_client.execute(cargo_req, stdout_path=stdout, stderr_path=log, check=True)
    )
    wall = time.monotonic() - start
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    if timing.stat().st_mtime_ns == previous:
        raise ValueError("stale timing report")
    shutil.copyfile(timing, dest / "timing.html")
    text = log.read_text()
    report = parse_report(timing.read_text(), text, managed=True)
    verified = None
    if opts.empty_target:
        events = stdout.read_text()
        verified = verify_rebuild(events, target)
        if verified + events.count('"reason":"build-script-executed"') != len(
            report.units
        ):
            raise ValueError("incomplete artifact stream for empty target")
    if opts.cold_cache:
        root = Path(_env.require(EnvKey.SOLDR_CACHE_DIR))
        verify_cold_journal(root / "cache/zccache/history", report.hits, report.misses)
    if opts.expect not in {u.package for u in report.units}:
        raise ValueError(f"expected rebuild of {opts.expect}")
    sample = Sample(
        opts.revision,
        cmd,
        asyncio.run(
            soldr_client.execute(SoldrVersionRequest(deadline_secs=60.0), check=True)
        ).stdout.strip(),
        asyncio.run(
            soldr_client.execute(
                SoldrRustcVerboseVersionRequest(uppercase_v=True, deadline_secs=60.0),
                check=True,
            )
        ).stdout.strip(),
        next(
            line
            for line in Path("/proc/cpuinfo").read_text().splitlines()
            if line.startswith("model name")
        )
        .split(":")[-1]
        .strip(),
        len(os.sched_getaffinity(0)),
        int(Path("/proc/meminfo").read_text().split()[1]),
        load,
        settings_snapshot(),
        wall,
        usage.ru_maxrss,
        usage.ru_utime + usage.ru_stime,
        report,
        verified,
    )
    (dest / "sample.json").write_text(json.dumps(asdict(sample), indent=2) + "\n")
    print(
        dest, round(wall, 2), len(report.units), report.hits, report.misses, flush=True
    )


if __name__ == "__main__":
    main()
