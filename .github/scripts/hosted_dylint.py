"""Connect the canonical Linux lint lane to the Dylint foundation (#5931)."""

# pyright: strict

from __future__ import annotations

import re
import shutil
import sys
from collections.abc import Callable, Mapping, Sequence
from enum import Enum
from pathlib import Path

# The isolated CI interpreter (-I) omits the script directory.
sys.path.insert(0, str(Path(__file__).resolve().parent))  # pyright: ignore[reportSysPathMutation]

import dylint_restore  # noqa: E402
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


def _safe_destinations(workspace: Path) -> bool:
    lane = workspace / "target/lint-targets" / f"dylint-{DEFAULT_TARGET}"
    return all(
        dylint_restore.direct(path)
        for path in (_retained(workspace), lane, workspace / "target/dylint")
    )


ToolchainResolver = Callable[[Path], dylint_toolchain_channel.DylintToolchain]


def _admit_producer(
    workspace: Path,
    cache: Path,
    env: Mapping[str, str],
    *,
    exact_hit: bool,
    resolve_toolchain: ToolchainResolver = dylint_toolchain_channel.resolve,
) -> None:
    root = workspace / "target/dylint"
    analysis = root / "target"
    node = parse_cache_mode(env.get("FORGE_CACHE_MODE", "")) is CacheMode.NODE
    # After quarantine, node attachment creates two empty leased destinations.
    # Keep these writable so a successful cold run can seal the slot.
    if node and all(
        link.is_symlink()
        and link.resolve() == cache.parent / "dylint-trees" / link.name
        and link.is_dir()
        and not any(link.iterdir())
        for link in (analysis, root / "libraries")
    ):
        return
    warm = (
        node
        and not _env.flag_value(env.get("FORGE_SEED_DYLINT", ""))
        and _env.flag_value(env.get("FORGE_CACHE_WARM", ""))
        and analysis.is_symlink()
    )
    if (exact_hit or warm) and _analysis_root_valid(analysis, cache):
        channel = resolve_toolchain(workspace).channel
        target = analysis / f"{channel}-{DEFAULT_TARGET}" / DEFAULT_TARGET
        if not any(p.is_symlink() for p in analysis.rglob("*")) and _has_host_analysis(
            target
        ):
            return
    dylint_restore.discard(workspace)


def prepare(workspace: Path, cache: Path) -> None:
    retained = _retained(workspace)
    lane = workspace / "target/lint-targets" / f"dylint-{DEFAULT_TARGET}"
    analysis = workspace / "target/dylint/target"
    if not _safe_destinations(workspace) or not _analysis_root_valid(analysis, cache):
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
    if not _safe_destinations(workspace):
        return False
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
    if snapshot.exists() or snapshot.is_symlink():
        return False
    snapshot.mkdir()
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
    workspace: Path,
    cache: Path,
    env: Mapping[str, str],
    *,
    exact_hit: bool,
    resolve_toolchain: ToolchainResolver = dylint_toolchain_channel.resolve,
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

    channel = resolve_toolchain(workspace).channel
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
    if not _safe_destinations(workspace):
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


def main(
    argv: Sequence[str] | None = None,
    *,
    resolve_toolchain: ToolchainResolver = dylint_toolchain_channel.resolve,
) -> None:
    args = list(sys.argv[1:] if argv is None else argv)
    action = Action(args[0])
    workspace = Path.cwd()
    cache = _env.get(EnvKey.SOLDR_CACHE_DIR)
    env = _env.snapshot()
    eligible = parse_publication_permission(env)
    if action is Action.PREPARE:
        if not cache or not _safe_destinations(workspace):
            return
        exact_hit = args[1:] == ["true"]
        if eligible:
            _admit_producer(
                workspace,
                Path(cache),
                env,
                exact_hit=exact_hit,
                resolve_toolchain=resolve_toolchain,
            )
            prepare(workspace, Path(cache))
            dylint_toolchain_channel.emit("publish_dylint", "true")
        else:
            prepare_consumer(
                workspace,
                Path(cache),
                env,
                exact_hit=exact_hit,
                resolve_toolchain=resolve_toolchain,
            )
        return
    staged = bool(
        eligible
        and cache
        and stage(workspace, Path(cache), resolve_toolchain(workspace).channel)
    )
    print(f"hosted Dylint: producer={_env.get(EnvKey.GITHUB_SHA)} staged={staged}")
    dylint_toolchain_channel.emit("staged", str(staged).lower())


if __name__ == "__main__":
    main()
