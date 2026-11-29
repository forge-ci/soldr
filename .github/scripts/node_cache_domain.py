#!/usr/bin/env python3
"""Back the host CI cache domain with a forge node-local cache (gh-runner#405).

Self-hosted forge Dells mount a persistent per-tenant cache into the job
container and export ``FORGE_NODE_CACHE=1`` plus ``SOLDR_CACHE_DIR`` (the
mounted soldr root). On those hosts the actions/cache restore/save steps are
skipped and this script points the job's canonical paths at the mount instead:

* ``<runner.temp>/soldr-host-ci/<target>``  -> ``<slot>/host-ci``
* ``target/dylint/{libraries,target}``      -> ``<slot>/dylint-trees/...``

Every later step keeps using the same ``runner.temp`` paths, so hosted
runners (no ``FORGE_NODE_CACHE``) are byte-for-byte unchanged.

One soldr daemon owns a root at a time, so concurrent jobs on one node must
not share a root. ``acquire`` leases the first free slot directory
(``mkdir`` is atomic) and ``release`` drops it. A lease older than
``STALE_SECS`` belongs to a killed job and is reclaimed. When no slot is
free the job runs cold in ``runner.temp`` -- slower, never wrong.

Usage:
  node_cache_domain.py acquire --target T --runner-temp DIR --workspace DIR
  node_cache_domain.py release --runner-temp DIR
"""

from __future__ import annotations

import argparse
import os
import shutil
import sys
import time
from pathlib import Path

SLOTS = 4
STALE_SECS = 6 * 3600
LEASE = ".lease"
STATE_FILE = "forge-node-cache-slot"
DYLINT_TREES = ("libraries", "target")


def enabled(env: dict[str, str]) -> bool:
    return env.get("FORGE_NODE_CACHE") == "1" and bool(env.get("SOLDR_CACHE_DIR"))


def _try_lease(slot: Path, owner: str, now: float) -> bool:
    lease = slot / LEASE
    slot.mkdir(parents=True, exist_ok=True)
    try:
        lease.mkdir()
    except FileExistsError:
        try:
            age = now - lease.stat().st_mtime
        except FileNotFoundError:
            return False
        if age < STALE_SECS:
            return False
        shutil.rmtree(lease, ignore_errors=True)
        try:
            lease.mkdir()
        except FileExistsError:
            return False
    (lease / "owner").write_text(owner + "\n", encoding="utf-8")
    return True


def _link(link: Path, dest: Path) -> None:
    dest.mkdir(parents=True, exist_ok=True)
    if link.is_symlink() or link.is_file():
        link.unlink()
    elif link.exists():
        shutil.rmtree(link)
    link.parent.mkdir(parents=True, exist_ok=True)
    link.symlink_to(dest, target_is_directory=True)


def acquire(
    env: dict[str, str], target: str, runner_temp: Path, workspace: Path
) -> Path | None:
    if not enabled(env):
        print("node cache: FORGE_NODE_CACHE unset -- using runner.temp domain")
        return None
    root = Path(env["SOLDR_CACHE_DIR"]) / "soldr-host-ci" / target
    owner = f"{env.get('GITHUB_RUN_ID', '?')}/{env.get('GITHUB_JOB', '?')}"
    now = time.time()
    slot = next(
        (
            root / f"slot-{i}"
            for i in range(SLOTS)
            if _try_lease(root / f"slot-{i}", owner, now)
        ),
        None,
    )
    if slot is None:
        print(f"node cache: all {SLOTS} slots under {root} busy -- running cold")
        return None
    _link(runner_temp / "soldr-host-ci" / target, slot / "host-ci")
    for tree in DYLINT_TREES:
        _link(workspace / "target" / "dylint" / tree, slot / "dylint-trees" / tree)
    (runner_temp / STATE_FILE).write_text(str(slot), encoding="utf-8")
    print(f"node cache: leased {slot}")
    return slot


def release(runner_temp: Path) -> None:
    state = runner_temp / STATE_FILE
    if not state.is_file():
        return
    slot = Path(state.read_text(encoding="utf-8").strip())
    shutil.rmtree(slot / LEASE, ignore_errors=True)
    state.unlink()
    print(f"node cache: released {slot}")


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("acquire", "release"))
    parser.add_argument("--target")
    parser.add_argument("--runner-temp", type=Path, required=True)
    parser.add_argument("--workspace", type=Path, default=Path.cwd())
    args = parser.parse_args(argv)
    if args.action == "release":
        release(args.runner_temp)
        return 0
    if not args.target:
        parser.error("acquire needs --target")
    acquire(dict(os.environ), args.target, args.runner_temp, args.workspace)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
