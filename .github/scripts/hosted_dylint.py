"""Connect the canonical Linux lint lane to the Dylint foundation (#5931)."""

# pyright: strict

from __future__ import annotations

import re
import shutil
import sys
from collections.abc import Mapping
from enum import Enum
from pathlib import Path

import dylint_toolchain_channel
from forge_env import (
    DEFAULT_TARGET,
    CacheMode,
    GitHubEvent,
    Trust,
    parse_cache_mode,
    parse_github_event,
    parse_trust,
    stage_save_dylint_trees,
)

import soldr._env as _env
from soldr._env import EnvKey


def can_publish(env: Mapping[str, str]) -> bool:
    return (
        parse_github_event(env.get(EnvKey.GITHUB_EVENT_NAME.value, ""))
        is GitHubEvent.PUSH
        and env.get(EnvKey.GITHUB_REF.value) == "refs/heads/main"
        and env.get(EnvKey.GITHUB_REPOSITORY.value) == "forge-ci/soldr"
        and (
            parse_cache_mode(env.get("FORGE_CACHE_MODE", "")),
            parse_trust(env.get("FORGE_TRUST", "")),
        )
        in ((CacheMode.NODE, Trust.TRUSTED), (CacheMode.ACTIONS, Trust.HOSTED))
    )


def _retained(workspace: Path) -> Path:
    # Same depth as lint-targets/dylint-<host>/dylint so Soldr's relative
    # library-store links survive pruning the ephemeral parent (#5122).
    return workspace / "target/host/linux/dylint"


def _analysis_root_valid(analysis: Path, cache: Path) -> bool:
    # A node probe links the private workspace into its leased slot. A
    # hosted runner restores directly into the workspace.
    expected = (
        cache.parent / "dylint-trees/target" if analysis.is_symlink() else analysis
    )
    return analysis.resolve() == expected.absolute()


def prepare(workspace: Path, cache: Path) -> None:
    retained = _retained(workspace)
    lane = workspace / "target/lint-targets" / f"dylint-{DEFAULT_TARGET}"
    analysis = workspace / "target/dylint/target"
    if not _analysis_root_valid(analysis, cache):
        raise ValueError("unexpected Dylint analysis root")
    analysis.mkdir(parents=True, exist_ok=True)
    retained.mkdir(parents=True)
    (retained / "target").symlink_to(analysis, target_is_directory=True)
    lane.mkdir(parents=True, exist_ok=True)
    (lane / "dylint").symlink_to(retained, target_is_directory=True)
    print(f"hosted Dylint: {lane} analysis={analysis.resolve()}")


def stage(workspace: Path, cache: Path, channel: str) -> bool:
    """Require the host lane's active store and matching analysis, even on a warm node."""
    retained = _retained(workspace)
    store = (retained / "libraries").resolve()
    abi = f"{channel}-{DEFAULT_TARGET}"
    if store.parent != (cache / "dylint/libraries").resolve() or not re.fullmatch(
        re.escape(abi) + "-[0-9a-f]{16}", store.name
    ):
        return False
    shared = store / "shared"
    digest = shared / ".soldr-source-digest-soldr_dylints"
    library = shared / "release" / f"libsoldr_dylints@{abi}.so"
    root = workspace / "target/dylint"
    analysis = root / "target"
    if (
        not _analysis_root_valid(analysis, cache)
        or (retained / "target").resolve() != analysis.resolve()
        or not digest.is_file()
        or not re.fullmatch("[0-9a-f]{64}", digest.read_text(encoding="ascii"))
        or not library.is_file()
        or not library.stat().st_size
        or any(path.is_symlink() for path in analysis.rglob("*"))
        or not any(
            not p.is_symlink() and p.is_file() and p.stat().st_size
            for p in (analysis / abi / DEFAULT_TARGET).rglob("libsoldr_platform*.rmeta")
        )
    ):
        return False

    # Never export the whole shared store (other libraries, lease files and
    # absolute checkout links), nor import an archive into a keyed store.
    snapshot = retained / "snapshot"
    for src in (library, digest):
        if src.is_symlink() or src.resolve() != src:
            return False
        dst = snapshot / src.relative_to(store)
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, dst)
    link = retained / "staging"
    link.symlink_to(snapshot, target_is_directory=True)
    link.replace(root / "libraries")
    print(f"hosted Dylint: library={library} analysis={analysis.resolve()}")
    return stage_save_dylint_trees(workspace)


class Action(Enum):
    PREPARE = "prepare"
    STAGE = "stage"


def main() -> None:
    action = Action(sys.argv[1])
    workspace = Path.cwd()
    cache = _env.get(EnvKey.SOLDR_CACHE_DIR)
    eligible = can_publish(_env.snapshot())
    if action is Action.PREPARE:
        if eligible and cache:
            prepare(workspace, Path(cache))
        else:
            return
        dylint_toolchain_channel.emit("publish_dylint", "true")
        return
    staged = bool(
        eligible
        and cache
        and stage(
            workspace, Path(cache), dylint_toolchain_channel.resolve(workspace).channel
        )
    )
    print(f"hosted Dylint: producer={_env.get(EnvKey.GITHUB_SHA)} staged={staged}")
    dylint_toolchain_channel.emit("staged", str(staged).lower())


if __name__ == "__main__":
    main()
