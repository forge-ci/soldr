#!/usr/bin/env python3
"""Back the host CI cache domain with a forge node-local cache (gh-runner#405).

Self-hosted forge Dells export ``FORGE_NODE_CACHE=1`` and mount tool caches
into the job container. With all four tool directories provided (gh-runner#412),
the per-slot zccache mount backs the CI cache domain. Acquire the slot
before setup-soldr can replace the runner's cache variables, then select it
after setup. The daemon opens the real directory ``<slot>/host-ci``.

The Dylint trees are linked separately:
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
  node_cache_domain.py select --target T --runner-temp DIR
  node_cache_domain.py attach-dylint --runner-temp DIR --workspace DIR
  node_cache_domain.py release --runner-temp DIR
"""

from __future__ import annotations

import argparse
import os
import shutil
import stat
import sys
import time
from collections.abc import Callable
from pathlib import Path
from uuid import uuid4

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
    github_env = env.get("GITHUB_ENV")
    if not cache_enabled:
        print("node cache: FORGE_NODE_CACHE unset -- using runner.temp domain")
        return None
    mount = Path(env["ZCCACHE_CACHE_DIR"] if runner_slot else env["SOLDR_CACHE_DIR"])
    root = mount.resolve() / "soldr-host-ci" / target
    if root.is_relative_to(runner_temp.resolve()):
        print(f"node cache: ignoring temporary cache root {root}")
        return None
    slot: Path | None
    if runner_slot:
        # The Soldr mount is shared. Keep daemon state in the isolated mount.
        slot = root
        print(f"node cache: using runner slot {slot}")
    else:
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
    warm = (slot / WARM).is_file()
    if warm:
        attach_dylint(runner_temp, workspace)
    if github_env:
        with Path(github_env).open("a", encoding="utf-8") as output:
            output.write("FORGE_NODE_CACHE_HELD=1\n")
            if warm:
                output.write("FORGE_NODE_CACHE_WARM=1\n")
    return slot


TIER_TWO_ARCHIVE = Path("target/.soldr-tier2/daemon-state")
TIER_TWO_STORE = Path("cache/zccache/daemon-state")


def _link_or_copy(source: str, destination: str) -> str:
    try:
        os.link(source, destination)
    except OSError:
        return shutil.copy2(source, destination)
    return destination


def stage_tier_two_archive(workspace: Path, domain: Path) -> None:
    """Snapshot the stopped daemon's store to a real workspace-relative path."""
    shutil.copytree(
        domain / TIER_TWO_STORE,
        workspace / TIER_TWO_ARCHIVE,
        copy_function=_link_or_copy,
        symlinks=True,
    )


def import_tier_two_archive(workspace: Path, domain: Path) -> None:
    """Add restored generations while retaining any existing node-local ones."""
    archive = workspace / TIER_TWO_ARCHIVE
    store = domain / TIER_TWO_STORE
    store.parent.mkdir(parents=True, exist_ok=True)
    if not store.exists():
        shutil.move(archive, store)
        return
    for generation in archive.iterdir():
        destination = store / generation.name
        if not destination.exists() and not destination.is_symlink():
            shutil.move(generation, destination)
    shutil.rmtree(archive)


def rebase_tier_two_lineages(store: Path, source: Path, bootstrap: Path) -> None:
    """Map restored generation markers to this job's two daemon binary paths."""
    destinations = ((source.parts[-4:], source), (bootstrap.parts[-3:], bootstrap))
    for marker in store.glob("embedded-v1-soldr-daemon-*/image-source"):
        if marker.parent.is_symlink() or marker.is_symlink() or not marker.is_file():
            continue
        old = Path(marker.read_text(encoding="utf-8"))
        for suffix, canonical in destinations:
            if old.parts[-len(suffix) :] == suffix and old != canonical:
                marker.write_text(str(canonical), encoding="utf-8")
                break


def select(env: dict[str, str], target: str, runner_temp: Path) -> None:
    state = runner_temp / STATE_FILE
    if state.is_file():
        slot = Path(state.read_text(encoding="utf-8").strip())
        domain = slot / "host-ci"
    else:
        domain = runner_temp / "soldr-host-ci" / target
    if domain.is_symlink():
        raise ValueError(f"host CI cache root is a symlink: {domain}")
    domain.mkdir(parents=True, exist_ok=True)
    cache = domain / "cache/zccache"
    with Path(env["GITHUB_ENV"]).open("a", encoding="utf-8") as output:
        output.write(f"SOLDR_CACHE_DIR={domain}\n")
        output.write(f"ZCCACHE_CACHE_DIR={cache}\n")
        # The selected directory is inside the product root, even on a Dell.
        # Keep the normal lineage-adoption path for this managed store (#4412).
        output.write(f"SOLDR_MANAGED_ZCCACHE_CACHE_DIR={cache}\n")


def _retry_read_only_cleanup(
    remove: Callable[[str], object],
    path: str,
    error: BaseException,
) -> None:
    if not isinstance(error, PermissionError) or remove not in (os.unlink, os.rmdir):
        raise error
    entry = Path(path)
    parent = entry.parent
    # On Unix, unlink needs write access to the containing directory.
    # Leave object file modes alone since they may have other hard links.
    parent.chmod(parent.stat().st_mode | stat.S_IWUSR)
    if os.name == "nt" and remove is os.unlink and not entry.is_symlink():
        entry.chmod(entry.stat().st_mode | stat.S_IWUSR)
    remove(path)


def _discard_dylint_tree(path: Path) -> None:
    try:
        if path.is_symlink():
            path.unlink()
        else:
            # onerror also works with the runner's older system Python.
            # pylint: disable-next=deprecated-argument
            shutil.rmtree(
                path,
                onerror=lambda remove, entry, error: _retry_read_only_cleanup(
                    remove, entry, error[1]
                ),
            )
    except FileNotFoundError:
        pass
    except OSError as exc:
        print(f"::warning::node cache: could not remove {path}: {exc}")


def _replace_dylint_tree(source: Path, dest: Path) -> None:
    dest.parent.mkdir(parents=True, exist_ok=True)
    # Same-parent renames also work when we cannot modify the old tree's "..".
    suffix = uuid4().hex
    incoming = dest.with_name(f".{dest.name}-{suffix}.incoming")
    previous = dest.with_name(f".{dest.name}-{suffix}.previous")
    keep_previous = False
    try:
        shutil.copytree(source, incoming, symlinks=True)
        if dest.is_symlink() or dest.exists():
            dest.rename(previous)
            keep_previous = True
        try:
            incoming.rename(dest)
        except (Exception, KeyboardInterrupt):
            if keep_previous:
                previous.rename(dest)
                keep_previous = False
            raise
        keep_previous = False
    finally:
        _discard_dylint_tree(incoming)
        if keep_previous:
            print(f"::warning::node cache: previous Dylint tree retained at {previous}")
        else:
            _discard_dylint_tree(previous)


def attach_dylint(runner_temp: Path, workspace: Path) -> None:
    try:
        state = runner_temp / STATE_FILE
        if not state.is_file():
            return
        slot = Path(state.read_text(encoding="utf-8").strip())
        for tree in DYLINT_TREES:
            path = workspace / "target" / "dylint" / tree
            dest = slot / "dylint-trees" / tree
            # Tar can replace a symlink at an archive root. Adopt the restored
            # tree before linking the workspace back to the slot.
            if path.is_dir() and not path.is_symlink():
                _replace_dylint_tree(path, dest)
            _link(path, dest)
    # Cache population is optional, including on unexpected failures.
    # pylint: disable-next=broad-exception-caught
    except (Exception, KeyboardInterrupt) as exc:
        print(f"::warning::node cache: could not attach Dylint trees: {exc}")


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
    parser.add_argument(
        "action",
        choices=(
            "acquire",
            "select",
            "import-tier-two",
            "stage-tier-two",
            "attach-dylint",
            "release",
        ),
    )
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
    if args.action == "stage-tier-two":
        stage_tier_two_archive(args.workspace, Path(os.environ["SOLDR_CACHE_DIR"]))
        return 0
    if not args.target:
        parser.error(f"{args.action} needs --target")
    if args.action == "select":
        select(dict(os.environ), args.target, args.runner_temp)
    elif args.action == "import-tier-two":
        bootstrap = shutil.which("soldr")
        if bootstrap is None:
            parser.error("import-tier-two needs the bootstrap soldr on PATH")
        source_dir = args.runner_temp / "soldr-source-driver" / args.target / "debug"
        rebase_tier_two_lineages(
            args.workspace / TIER_TWO_ARCHIVE,
            (source_dir / "soldr-daemon").resolve(),
            Path(bootstrap).resolve().with_name("soldr-daemon").resolve(),
        )
        import_tier_two_archive(args.workspace, Path(os.environ["SOLDR_CACHE_DIR"]))
    else:
        acquire(dict(os.environ), args.target, args.runner_temp, args.workspace)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
