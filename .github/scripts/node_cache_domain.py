#!/usr/bin/env python3
"""Back the host CI cache domain with a forge node-local cache (gh-runner#405).

Self-hosted forge Dells export ``FORGE_NODE_CACHE=1`` and mount tool caches
into the job container. With all four tool directories provided (gh-runner#412),
the per-slot zccache mount backs the CI cache domain. This script points the
job's canonical paths at the slot:

* ``<runner.temp>/soldr-host-ci/<target>``  -> ``<slot>/host-ci``
* ``target/dylint/{libraries,target}``      -> ``<slot>/dylint-trees/...``

Cold slots are seeded by the actions/cache restore steps. A successful job
marks its slot warm, so the next job can skip those restores. Saves are only
needed when the job has no persistent slot.

Older runners that only provide the shared Soldr root still need leases.
``acquire`` leases the first free slot directory (``mkdir`` is atomic) and
``release`` drops it. A lease older than ``STALE_SECS`` is reclaimed. When no
slot is free the job uses the standard actions/cache path in ``runner.temp``.

Usage:
  node_cache_domain.py acquire --target T --runner-temp DIR --workspace DIR
  node_cache_domain.py attach-dylint --runner-temp DIR --workspace DIR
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
WARM = ".warm"
STATE_FILE = "forge-node-cache-slot"
DYLINT_TREES = ("libraries", "target")
RUNNER_CACHE_DIRS = (
    "SOLDR_CACHE_DIR",
    "ZCCACHE_CACHE_DIR",
    "CARGO_HOME",
    "RUSTUP_HOME",
)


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
    cache_enabled = enabled(env)
    runner_slot = cache_enabled and all(env.get(name) for name in RUNNER_CACHE_DIRS)
    domain = runner_temp / "soldr-host-ci" / target
    github_env = env.get("GITHUB_ENV")
    if github_env and not runner_slot:
        with Path(github_env).open("a", encoding="utf-8") as output:
            output.write(f"ZCCACHE_CACHE_DIR={domain / 'cache' / 'zccache'}\n")
    if not cache_enabled:
        print("node cache: FORGE_NODE_CACHE unset -- using runner.temp domain")
        return None
    slot: Path | None
    if runner_slot:
        # The Soldr mount is shared. Keep daemon state in the isolated mount.
        slot = Path(env["ZCCACHE_CACHE_DIR"]) / "soldr-host-ci" / target
        print(f"node cache: using runner slot {slot}")
    else:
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
            print(
                f"node cache: all {SLOTS} slots under {root} busy -- using actions/cache"
            )
            return None
        print(f"node cache: leased {slot}")
    runner_temp.mkdir(parents=True, exist_ok=True)
    (runner_temp / STATE_FILE).write_text(str(slot), encoding="utf-8")
    _link(domain, slot / "host-ci")
    warm = (slot / WARM).is_file()
    if warm:
        attach_dylint(runner_temp, workspace)
    if github_env:
        with Path(github_env).open("a", encoding="utf-8") as output:
            output.write("FORGE_NODE_CACHE_HELD=1\n")
            if warm:
                output.write("FORGE_NODE_CACHE_WARM=1\n")
    return slot


def attach_dylint(runner_temp: Path, workspace: Path) -> None:
    state = runner_temp / STATE_FILE
    if not state.is_file():
        return
    slot = Path(state.read_text(encoding="utf-8").strip())
    for tree in DYLINT_TREES:
        path = workspace / "target" / "dylint" / tree
        dest = slot / "dylint-trees" / tree
        # Tar can replace a symlink at an archive root. Adopt the real
        # directories after extraction, then link the job to the slot.
        if path.is_dir() and not path.is_symlink():
            dest.parent.mkdir(parents=True, exist_ok=True)
            if dest.exists():
                shutil.copytree(path, dest, dirs_exist_ok=True, symlinks=True)
            else:
                shutil.move(path, dest)
        _link(path, dest)


def release(runner_temp: Path, *, success: bool = False) -> None:
    state = runner_temp / STATE_FILE
    if not state.is_file():
        return
    slot = Path(state.read_text(encoding="utf-8").strip())
    try:
        if success:
            (slot / WARM).touch()
    finally:
        shutil.rmtree(slot / LEASE, ignore_errors=True)
        state.unlink()
    print(f"node cache: finished {slot}")


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("acquire", "attach-dylint", "release"))
    parser.add_argument("--target")
    parser.add_argument("--runner-temp", type=Path, required=True)
    parser.add_argument("--workspace", type=Path, default=Path.cwd())
    args = parser.parse_args(argv)
    if args.action == "release":
        release(
            args.runner_temp,
            success=os.environ.get("FORGE_NODE_CACHE_JOB_STATUS") == "success",
        )
        return 0
    if args.action == "attach-dylint":
        attach_dylint(args.runner_temp, args.workspace)
        return 0
    if not args.target:
        parser.error("acquire needs --target")
    acquire(dict(os.environ), args.target, args.runner_temp, args.workspace)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
