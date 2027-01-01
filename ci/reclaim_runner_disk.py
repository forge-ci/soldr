"""Reclaim disk on a GitHub-hosted Linux runner before builds or archive replay.

The setup-soldr smoke lane builds and nextests ``soldr-cli`` on a stock
``ubuntu-24.04`` runner. soldr's fail-closed disk guard
(``crates/soldr-cli/src/gc/disk.rs``) blocks a build below 5 GiB free, and the
runner image's preinstalled SDKs leave too little room for that build plus the
nested fixture compiles its tests launch (main run 41501629294:
``build volume has only 3.55 GiB free, below the 5 GiB block threshold``).
soldr was right to refuse; the lane never made room.

This removes a fixed, bounded list of preinstalled toolsets the lane never
uses, then asserts the workspace volume has at least ``--require-gib`` free and
exits 1 with a named diagnostic if not. It only acts on a GitHub-hosted Linux
runner (``GITHUB_ACTIONS=true``, ``RUNNER_ENVIRONMENT=github-hosted``); any
other host is refused rather than having system directories deleted.
"""

# pyright: strict

from __future__ import annotations

import argparse
import asyncio
import os
import shutil
import sys
from collections.abc import Callable
from enum import Enum
from pathlib import Path
from typing import NamedTuple

_REPO_ROOT = Path(__file__).resolve().parents[1]
for _p in (_REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncBinaryHostClient,
    AsyncBinaryHostError,
    SafeAbsolutePath,
    StdioMode,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position


def _make_binary_host_client() -> AsyncBinaryHostClient:
    return AsyncBinaryHostClient()


# Preinstalled runner-image toolsets this lane never touches. Rust, uv and
# PowerShell (the lane's pwsh steps) are deliberately absent.
RECLAIM_DIRS: tuple[str, ...] = (
    "/usr/share/dotnet",
    "/usr/local/lib/android",
    "/opt/ghc",
    "/usr/local/.ghcup",
    "/opt/hostedtoolcache/CodeQL",
    "/usr/share/swift",
    "/usr/local/share/chromium",
    "/usr/local/share/boost",
)

GIB = 1024**3


def free_gib(path: Path) -> float:
    return shutil.disk_usage(path).free / GIB


class RunnerEnvironment(Enum):
    GITHUB_HOSTED = "github-hosted"
    SELF_HOSTED = "self-hosted"
    OTHER = "other"


def parse_runner_environment(raw: str | None) -> RunnerEnvironment:
    if raw is None or raw == "github-hosted":
        return RunnerEnvironment.GITHUB_HOSTED
    if raw == "self-hosted":
        return RunnerEnvironment.SELF_HOSTED
    return RunnerEnvironment.OTHER


def is_github_hosted_linux(env: dict[str, str], platform: str = sys.platform) -> bool:
    return (
        platform.startswith("linux")
        and _env.flag(EnvKey.GITHUB_ACTIONS, env)
        and parse_runner_environment(env.get("RUNNER_ENVIRONMENT"))
        is RunnerEnvironment.GITHUB_HOSTED
    )


def remove_dir(path: str) -> None:
    if not os.path.isdir(path):
        print(f"reclaim: skip {path} (absent)")
        return
    # Root-owned image directories: sudo is passwordless on hosted runners.
    # Child output streams straight to the job log (no pipe capture).
    try:
        result = asyncio.run(
            _make_binary_host_client().sudo_rm_tree_one_fs(
                SafeAbsolutePath(path),
                stdio_mode=StdioMode.INHERIT,
                check=False,
            )
        )
    except AsyncBinaryHostError as exc:
        sys.stderr.write(f"reclaim: rm {path} failed ({exc})\n")
        return
    if result.returncode != 0:
        sys.stderr.write(f"reclaim: rm {path} failed ({result.returncode})\n")
    else:
        print(f"reclaim: removed {path}")


class _CliArgs(NamedTuple):
    volume: str
    require_gib: float


def parse_cli_args(parser: argparse.ArgumentParser, argv: list[str] | None) -> _CliArgs:
    raw = parser.parse_args(argv)
    return _CliArgs(volume=raw.volume, require_gib=raw.require_gib)


def main(
    argv: list[str] | None = None,
    *,
    platform: str = sys.platform,
    disk_free_gib: Callable[[Path], float] = free_gib,
    remove: Callable[[str], None] = remove_dir,
    make_client: Callable[[], AsyncBinaryHostClient] = _make_binary_host_client,
) -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument("--volume", default=_env.get(EnvKey.GITHUB_WORKSPACE, "."))
    parser.add_argument("--require-gib", type=float, default=20.0)
    args = parse_cli_args(parser, argv)

    if not is_github_hosted_linux(_env.snapshot(), platform):
        sys.stderr.write("reclaim: refusing: not a GitHub-hosted Linux runner\n")
        return 2

    volume = Path(args.volume)
    before = disk_free_gib(volume)
    print(f"reclaim: {volume} free before = {before:.2f} GiB")
    # Attribute image and restored build/cache bytes without deleting useful state.
    client = make_client()
    for candidate in ("/usr/share", "/usr/local/lib", "/opt", str(volume)):
        try:
            asyncio.run(
                client.disk_usage_summary(
                    Path(candidate), stdio_mode=StdioMode.INHERIT, check=False
                )
            )
        except AsyncBinaryHostError as exc:
            sys.stderr.write(f"reclaim: du {candidate} failed ({exc})\n")
    for path in RECLAIM_DIRS:
        remove(path)
    after = disk_free_gib(volume)
    print(f"reclaim: {volume} free after = {after:.2f} GiB (+{after - before:.2f})")
    if after < args.require_gib:
        sys.stderr.write(
            f"\x1b[31mreclaim: FATAL: only {after:.2f} GiB free on {volume} after "
            f"reclaim, below the lane's {args.require_gib:.0f} GiB floor; soldr's "
            "build or archive extraction cannot safely proceed.\x1b[0m\n"
        )
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
