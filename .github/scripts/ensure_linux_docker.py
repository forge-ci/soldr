#!/usr/bin/env python3
"""Switch Docker Desktop to Linux containers and wait for its engine to return."""

# pyright: strict

from __future__ import annotations

import argparse
import asyncio
import sys
import time
from pathlib import Path
from typing import NamedTuple

_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (_REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncDockerClient,
    AsyncDockerError,
    AsyncDockerManifest,
    DockerCliPath,
    DockerInfoRequest,
    DockerOsType,
    StdioMode,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position


def docker_info_command() -> list[str]:
    """Return the command that reports Docker's active server OS."""
    return list(AsyncDockerManifest().render(DockerInfoRequest(os_type_only=True)).argv)


def docker_cli_path(program_files: str | None) -> Path:
    """Resolve Docker Desktop's engine-switch executable on Windows."""
    if not program_files:
        raise ValueError("ProgramFiles is not set; cannot locate DockerCli.exe")
    return Path(program_files) / "Docker" / "Docker" / "DockerCli.exe"


async def _ensure_linux_docker_async(
    cli: Path,
    timeout_seconds: int,
    *,
    client: AsyncDockerClient | None = None,
    poll_interval_secs: float = 2.0,
) -> bool:
    docker = client or AsyncDockerClient()
    await docker.switch_linux_engine(
        DockerCliPath(str(cli)),
        deadline_secs=max(30.0, float(timeout_seconds)),
        stdio_mode=StdioMode.INHERIT,
        check=True,
    )
    deadline = time.monotonic() + timeout_seconds
    while True:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return False
        info = await docker.info_os_type(deadline_secs=min(15.0, max(1.0, remaining)))
        if info is not None and info.os_type is DockerOsType.LINUX:
            return True
        sleep_for = min(poll_interval_secs, max(0.0, deadline - time.monotonic()))
        if sleep_for <= 0:
            return False
        await asyncio.sleep(sleep_for)


class _CliArgs(NamedTuple):
    timeout_seconds: int


def parse_cli_args(parser: argparse.ArgumentParser, argv: list[str] | None) -> _CliArgs:
    raw = parser.parse_args(argv)
    return _CliArgs(timeout_seconds=raw.timeout_seconds)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--timeout-seconds", type=int, default=120)
    args = parse_cli_args(parser, argv)
    cli = docker_cli_path(_env.get(EnvKey.ProgramFiles))
    if not cli.is_file():
        parser.error(f"Docker Desktop CLI not found: {cli}")
    try:
        ready = asyncio.run(_ensure_linux_docker_async(cli, args.timeout_seconds))
    except AsyncDockerError as exc:
        print(str(exc), file=sys.stderr)
        return exc.returncode or 1
    if ready:
        print("Docker Linux engine is ready", flush=True)
        return 0
    parser.error(f"Docker did not report a Linux engine within {args.timeout_seconds}s")
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
