#!/usr/bin/env python3
"""Provision and execute the pinned Apple Silicon rust-objcopy before replay.

The macOS ARM release-archive replay launches nested Cargo fixtures.  The
host toolchain can contain rust-objcopy without the matching libLLVM.dylib,
which makes Cargo's strip warning a Soldr build failure several minutes into
the test run.  The llvm-tools component supplies the runtime library; invoking
the exact tool ahead of replay proves it is loadable in this environment.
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
    AsyncBinaryHostClient,
    AsyncBinaryHostError,
    AsyncCommandOutcome,
    AsyncCommandTransport,
    AsyncInvocationPlan,
    AsyncSoldrClient,
    AsyncSoldrError,
    AsyncSoldrOptions,
    CleanupState,
    ObjcopyToolPath,
    PartialOutputStatus,
    PipeDrainState,
    StdioMode,
    TerminationReason,
)

HOST = "aarch64-apple-darwin"


def _make_binary_host_client() -> AsyncBinaryHostClient:
    return AsyncBinaryHostClient()


def _transport_from_run(
    run: Callable[..., Any],
) -> AsyncCommandTransport | None:
    if run is subprocess.run:
        return None

    async def _adapted(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        run(list(plan.argv), check=True)
        return AsyncCommandOutcome(
            reason=TerminationReason.COMPLETED,
            returncode=0,
            stdout=b"",
            stderr=b"",
            partial=PartialOutputStatus(
                stdout=PipeDrainState.COMPLETE,
                stderr=PipeDrainState.COMPLETE,
                cleanup=CleanupState.NOT_NEEDED,
            ),
            elapsed_secs=0.0,
        )

    return _adapted


def provision_objcopy(
    soldr: Path,
    *,
    channel: str,
    rustc: Path,
    run: Callable[..., Any] = subprocess.run,
    binary_client: AsyncBinaryHostClient | None = None,
) -> Path:
    """Install LLVM tools through Soldr and smoke the pinned tool directly."""

    if not channel.strip() or not rustc.is_absolute():
        raise ValueError("channel must be nonblank and rustc must be an absolute path")
    client = AsyncSoldrClient(
        AsyncSoldrOptions(program=str(soldr)),
        transport=_transport_from_run(run),
    )
    asyncio.run(
        client.rustup_component_add(
            channel, "llvm-tools-preview", stdio_mode=StdioMode.INHERIT
        )
    )
    objcopy = rustc.parent.parent / "lib" / "rustlib" / HOST / "bin" / "rust-objcopy"
    if not objcopy.is_file():
        raise FileNotFoundError(f"pinned toolchain has no rust-objcopy: {objcopy}")
    client = binary_client if binary_client is not None else _make_binary_host_client()
    asyncio.run(client.objcopy_version(ObjcopyToolPath(str(objcopy)), check=True))
    return objcopy


class _CliArgs(NamedTuple):
    soldr: Path
    channel: str
    rustc: Path


def parse_cli_args(parser: argparse.ArgumentParser, argv: list[str] | None) -> _CliArgs:
    raw = parser.parse_args(argv)
    return _CliArgs(soldr=raw.soldr, channel=raw.channel, rustc=raw.rustc)


class Provision(Protocol):
    """`provision_objcopy`: install and smoke the pinned rust-objcopy."""

    def __call__(self, soldr: Path, *, channel: str, rustc: Path) -> Path: ...


def main(argv: list[str], *, provision: Provision = provision_objcopy) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--soldr", required=True, type=Path)
    parser.add_argument("--channel", required=True)
    parser.add_argument("--rustc", required=True, type=Path)
    args = parse_cli_args(parser, argv)
    try:
        objcopy = provision(args.soldr, channel=args.channel, rustc=args.rustc)
    except (
        AsyncBinaryHostError,
        OSError,
        subprocess.CalledProcessError,
        AsyncSoldrError,
        ValueError,
    ) as error:
        print(
            f"native ARM rust-objcopy runtime preflight failed: {error}",
            file=sys.stderr,
        )
        return 1
    print(f"native ARM rust-objcopy runtime ready: {objcopy}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
