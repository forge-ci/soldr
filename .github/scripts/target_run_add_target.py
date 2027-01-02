#!/usr/bin/env python3
"""Provision one explicitly required rustup target through packaged Soldr.

The target-run reusable workflow installs the repository's pinned toolchain
with the target-native Soldr artifact.  A few archive-replay regressions need
an additional rust standard library that is intentionally not in the
repository-wide ``rust-toolchain.toml``.  Keep that lane-local mutation here:
the workflow supplies the channel it already proved with ``toolchain ensure``
and this helper invokes *that same packaged Soldr binary*.

Usage:
    python .github/scripts/target_run_add_target.py \
      --soldr /path/to/soldr --channel 1.95.0 --target wasm32-wasip1-threads
"""

# pyright: strict

from __future__ import annotations

import argparse
import asyncio
import subprocess
import sys
from collections.abc import Callable
from pathlib import Path
from typing import Any, NamedTuple, Protocol

_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (_REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncSoldrClient,
    AsyncSoldrError,
    AsyncSoldrOptions,
    SoldrRustupTargetAddRequest,
    StdioMode,
)


def required_value(value: str) -> str:
    """Accept a nonblank workflow argument, never a silent default."""

    value = value.strip()
    if not value:
        raise argparse.ArgumentTypeError("value must not be empty")
    return value


def provision_target(
    soldr: Path,
    *,
    channel: str,
    target: str,
    run: Callable[..., Any] | None = None,
) -> None:
    """Install ``target`` in the already-provisioned ``channel`` via Soldr."""

    client = AsyncSoldrClient(AsyncSoldrOptions(program=str(soldr)))
    request = SoldrRustupTargetAddRequest(channel=channel, target=target)
    if run is not None:
        run(list(client.manifest.render(request).argv), check=True)
        return
    asyncio.run(client.execute(request, stdio_mode=StdioMode.INHERIT, check=True))


class CliArgs(NamedTuple):
    soldr: Path
    channel: str
    target: str


def parse_cli(argv: list[str]) -> CliArgs:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--soldr", type=Path, required=True)
    parser.add_argument("--channel", type=required_value, required=True)
    parser.add_argument("--target", type=required_value, required=True)
    raw = parser.parse_args(argv)
    return CliArgs(soldr=raw.soldr, channel=raw.channel, target=raw.target)


class ProvisionTarget(Protocol):
    """`provision_target`: install one target through Soldr; raises on failure."""

    def __call__(self, soldr: Path, *, channel: str, target: str) -> None: ...


def main(
    argv: list[str],
    *,
    provision: ProvisionTarget = provision_target,
) -> int:
    args = parse_cli(argv)

    try:
        provision(args.soldr, channel=args.channel, target=args.target)
    except (OSError, subprocess.CalledProcessError, AsyncSoldrError) as error:
        print(
            f"failed to provision {args.target} through Soldr: {error}", file=sys.stderr
        )
        return 1

    print(
        f"target-run toolchain: provisioned {args.target} for {args.channel} through Soldr"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
