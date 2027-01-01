"""Distinguish cold bootstrap compiles, warm reuse and Cargo-fresh outputs."""

# pyright: strict
from __future__ import annotations

import argparse
import re
from dataclasses import dataclass
from pathlib import Path
from typing import NamedTuple

_ANSI = re.compile(r"\x1b\[[0-9;]*m")
_UNIT = re.compile(r"soldr\[cache\]\s+\S+\s+\[(HIT!|MISS)\]")
_TOTAL = re.compile(r"soldr: cache (\d+) HIT, (\d+) MISS\b")
COLD_NOTICE = (
    "::notice::No compiler seed restored. Expected .soldr-dogfood/cache/zccache/daemon-state. "
    "The legacy runner.temp/soldr-build-under-test/cache/zccache path has a different "
    "Actions cache version. A successful Setup Soldr Action run on main seeds the new path."
)
WARM_ERROR = (
    "::error::The restored compiler seed yielded zero hits. Check daemon-state layout, "
    "compiler schema, toolchain, profile, host target and Cargo mirror configuration."
)


def seed_ready(store: Path) -> bool:
    """Index, pointer and manifest files alone cannot seed another compiler.

    zccache publishes each payload as `.staged-v2/<key>/<generation>/output-<n>`
    (`zccache-artifact/src/layout.rs`). It creates `artifacts/objects/` too, but
    puts nothing there.
    """
    return any(
        path.is_file() and not path.is_symlink() and path.stat().st_size > 0
        for path in store.glob("embedded-v1*/v*/artifacts/.staged-v2/*/*/output-*")
    )


@dataclass(frozen=True)
class Counts:
    hits: int
    misses: int


def _counts(text: str) -> Counts:
    totals = _TOTAL.findall(text)
    if totals:
        return Counts(sum(int(h) for h, _ in totals), sum(int(m) for _, m in totals))
    units = _UNIT.findall(text)
    return Counts(units.count("HIT!"), units.count("MISS"))


def verify(log: str, *, warm: bool = False) -> bool:
    text = _ANSI.sub("", log)
    counts = _counts(text)
    if counts.hits or counts.misses:
        return counts.hits > 0 or not warm
    # Cargo can reuse every output before the compiler wrapper is invoked.
    return bool(re.search(r"\bFinished .+profile .+ in ", text)) and not re.search(
        r"\bCompiling\s", text
    )


def main(path: Path, *, matched_key: str = "", release: bool = False) -> int:
    if not matched_key:
        print(COLD_NOTICE)
    # The baseline release driver intentionally differs from the dev producer.
    # A dev restore there can share host tools but does not promise release hits.
    log = path.read_text(encoding="utf-8", errors="replace")
    if verify(log, warm=bool(matched_key) and not release):
        return 0
    print(
        WARM_ERROR
        if verify(log)
        else "::error::No Soldr compiler cache activity. Check the wrapper and cache configuration."
    )
    return 1


class LogArgs(NamedTuple):
    log: Path
    cache_matched_key: str
    release: bool


class SeedArgs(NamedTuple):
    seed_store: Path


def parse_cli() -> LogArgs | SeedArgs:
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("log", nargs="?", type=Path)
    mode.add_argument("--seed-store", type=Path)
    parser.add_argument("--cache-matched-key", default="")
    parser.add_argument("--release", action="store_true")
    raw = parser.parse_args()
    if raw.seed_store is not None:
        return SeedArgs(raw.seed_store)
    return LogArgs(raw.log, raw.cache_matched_key, raw.release)


def cli() -> int:
    args = parse_cli()
    if isinstance(args, SeedArgs):
        if seed_ready(args.seed_store):
            return 0
        print(
            "::error::Refusing to publish an empty compiler seed. Check daemon-state under the dogfood cache root."
        )
        return 1
    return main(args.log, matched_key=args.cache_matched_key, release=args.release)


if __name__ == "__main__":
    raise SystemExit(cli())
