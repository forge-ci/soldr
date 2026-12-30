"""Connect the canonical Linux lint lane to the Dylint foundation (#5931)."""

# pyright: strict

from __future__ import annotations

import re
import shutil
import sys
from collections.abc import Mapping
from enum import Enum
from pathlib import Path

# The isolated CI interpreter (-I) omits the script directory.
sys.path.insert(0, str(Path(__file__).resolve().parent))  # pyright: ignore[reportSysPathMutation]

import dylint_toolchain_channel  # noqa: E402
from forge_env import (  # noqa: E402
    DEFAULT_TARGET,
    CacheMode,
    GitHubEvent,
    Trust,
    parse_cache_mode,
    parse_github_event,
    parse_trust,
    stage_save_dylint_trees,
)

import soldr._env as _env  # noqa: E402
from soldr._env import EnvKey  # noqa: E402


def parse_publication_permission(env: Mapping[str, str]) -> bool:
    if (
        parse_github_event(env.get(EnvKey.GITHUB_EVENT_NAME.value, ""))
        is not GitHubEvent.PUSH
        or env.get(EnvKey.GITHUB_REF.value) != "refs/heads/main"
        or env.get(EnvKey.GITHUB_REPOSITORY.value) != "forge-ci/soldr"
    ):
        return False
    mode = parse_cache_mode(env.get("FORGE_CACHE_MODE", ""))
    trust = parse_trust(env.get("FORGE_TRUST", ""))
    if mode is CacheMode.NODE:
        # Node slots suppress routine uploads. Only fill a missing exact key.
        return trust is Trust.TRUSTED
    return (
        mode is CacheMode.ACTIONS
        and trust in (Trust.TRUSTED, Trust.HOSTED)
        and _env.flag_value(env.get("FORGE_SAVE_TO_ACTIONS", ""))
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


def _has_host_analysis(target: Path) -> bool:
    # Cargo's build-dir layout pairs each output with a unit fingerprint.
    for unit in target.glob("*/build/soldr-platform/*"):
        metadata = unit / "out" / f"libsoldr_platform-{unit.name}.rmeta"
        fingerprint = unit / "fingerprint/lib-soldr_platform"
        if (
            metadata.is_file()
            and metadata.stat().st_size
            and fingerprint.is_file()
            and re.fullmatch(rb"[0-9a-f]{16}", fingerprint.read_bytes())
        ):
            return True
    return False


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
        or not _has_host_analysis(analysis / abi / DEFAULT_TARGET)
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


def prepare_consumer(
    workspace: Path, cache: Path, env: Mapping[str, str], *, exact_hit: bool
) -> None:
    """Connect an isolated copy only after a complete restore or trusted slot hit."""
    mode = parse_cache_mode(env.get("FORGE_CACHE_MODE", ""))
    trust = parse_trust(env.get("FORGE_TRUST", ""))
    if mode not in (CacheMode.NODE, CacheMode.ACTIONS) or trust not in (
        Trust.HOSTED,
        Trust.INTERNAL,
        Trust.TRUSTED,
    ):
        return
    source = workspace / "target/dylint/target"
    if not _analysis_root_valid(source, cache):
        return
    if source.is_symlink():
        if not (
            mode is CacheMode.NODE
            and trust is Trust.TRUSTED
            and _env.flag_value(env.get("FORGE_CACHE_WARM", ""))
        ):
            return
    elif not exact_hit:
        print("hosted Dylint: no exact restore, using normal preparation")
        return

    channel = dylint_toolchain_channel.resolve(workspace).channel
    abi = f"{channel}-{DEFAULT_TARGET}"
    tree = source / abi
    if (
        tree.is_symlink()
        or any(path.is_symlink() for path in tree.rglob("*"))
        or not _has_host_analysis(tree / DEFAULT_TARGET)
    ):
        print(f"hosted Dylint: incompatible or incomplete analysis at {tree}")
        return

    # Never run Cargo against the donor, including on a leased node. Build
    # the copy before linking so low disk or a failed copy leaves a cold lane.
    lane = workspace / "target/lint-targets" / f"dylint-{DEFAULT_TARGET}"
    retained = _retained(workspace)
    if retained.resolve() != retained or lane.resolve() != lane:
        print("hosted Dylint: unexpected link in private target path")
        return
    retained.mkdir(parents=True)
    private = retained / "target" / abi
    shutil.copytree(tree, private, symlinks=True)
    if any(path.is_symlink() for path in private.rglob("*")):
        return
    lane.mkdir(parents=True, exist_ok=True)
    (lane / "dylint").symlink_to(retained, target_is_directory=True)
    print(f"hosted Dylint: private analysis {tree.resolve()} -> {private} lane={lane}")


class Action(Enum):
    PREPARE = "prepare"
    STAGE = "stage"


def main() -> None:
    action = Action(sys.argv[1])
    workspace = Path.cwd()
    cache = _env.get(EnvKey.SOLDR_CACHE_DIR)
    env = _env.snapshot()
    eligible = parse_publication_permission(env)
    if action is Action.PREPARE:
        if not cache:
            return
        if eligible:
            prepare(workspace, Path(cache))
            dylint_toolchain_channel.emit("publish_dylint", "true")
        else:
            prepare_consumer(
                workspace,
                Path(cache),
                env,
                exact_hit=len(sys.argv) == 3 and _env.flag_value(sys.argv[2]),
            )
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
