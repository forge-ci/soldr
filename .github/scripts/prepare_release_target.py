#!/usr/bin/env python3
"""Retry Soldr release-target preparation after transient asset failures.

setup-soldr installs the pinned Soldr binary before it runs ``soldr prepare``.
If a large catalogue asset is corrupted in transit, the action step can fail
after installation.  This helper reuses that exact binary, isolates each
attempt's GitHub environment records, and publishes only a successful set.
"""

# pyright: strict

from __future__ import annotations

import argparse
import asyncio
import shutil
import sys
import tempfile
import time
from collections.abc import Callable
from pathlib import Path
from typing import NamedTuple

_BOOT_ROOT = Path(__file__).resolve().parents[2]
for _p in (_BOOT_ROOT / "src", _BOOT_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncCommandTransport,
    AsyncSoldrClient,
    AsyncSoldrOptions,
    SoldrPrepareRequest,
    StdioMode,
)


async def prepare_target_async(
    *,
    soldr: str,
    target: str,
    github_env: Path,
    attempts: int = 3,
    transport: AsyncCommandTransport | None = None,
    sleep: Callable[[float], None] = time.sleep,
) -> None:
    if attempts < 1:
        raise ValueError("attempts must be at least one")

    client = AsyncSoldrClient(AsyncSoldrOptions(program=soldr), transport=transport)
    last_returncode = 1
    for attempt in range(1, attempts + 1):
        with tempfile.TemporaryDirectory(prefix="soldr-release-prepare-") as raw:
            attempt_env = Path(raw, "github-env")
            completed = await client.prepare(
                SoldrPrepareRequest(target=target, github_env=attempt_env),
                stdio_mode=StdioMode.INHERIT,
                check=False,
            )
            last_returncode = completed.returncode
            if completed.returncode == 0:
                payload = attempt_env.read_bytes() if attempt_env.is_file() else b""
                if payload and not payload.endswith(b"\n"):
                    payload += b"\n"
                with github_env.open("ab") as destination:
                    destination.write(payload)
                print(
                    f"release target preparation succeeded on attempt {attempt}/{attempts}"
                )
                return

        if attempt < attempts:
            delay = 5 * attempt
            print(
                f"release target preparation failed on attempt {attempt}/{attempts}; "
                f"retrying in {delay}s"
            )
            sleep(delay)

    raise RuntimeError(
        f"soldr prepare failed for {target} after {attempts} attempts "
        f"(last exit code {last_returncode})"
    )


def prepare_target(
    *,
    soldr: str,
    target: str,
    github_env: Path,
    attempts: int = 3,
    sleep: Callable[[float], None] = time.sleep,
) -> None:
    asyncio.run(
        prepare_target_async(
            soldr=soldr,
            target=target,
            github_env=github_env,
            attempts=attempts,
            sleep=sleep,
        )
    )


class CliArgs(NamedTuple):
    target: str
    github_env: Path
    attempts: int
    soldr: str | None


def parse_cli(parser: argparse.ArgumentParser, argv: list[str] | None) -> CliArgs:
    raw = parser.parse_args(argv)
    return CliArgs(
        target=raw.target,
        github_env=raw.github_env,
        attempts=raw.attempts,
        soldr=raw.soldr,
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", required=True)
    parser.add_argument("--github-env", required=True, type=Path)
    parser.add_argument("--attempts", type=int, default=3)
    parser.add_argument("--soldr", default=shutil.which("soldr"))
    args = parse_cli(parser, None)
    if not args.soldr:
        parser.error("the failed setup-soldr step did not leave soldr on PATH")
    prepare_target(
        soldr=args.soldr,
        target=args.target,
        github_env=args.github_env,
        attempts=args.attempts,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
