#!/usr/bin/env python3
"""Smoke-test the standalone musl release binary (soldr#2469 step 2.2).

The musllinux wheel smoke proves pip installation. This independent gate keeps
covering the statically-linked binary uploaded in the release archive and
checks both the ``--version`` and ``version --json`` dispatch paths.

Usage (CI):
    python3 .github/scripts/smoke_musl_binary.py \
        --target x86_64-unknown-linux-musl --binary soldr --expected-version v0.9.2
"""

# pyright: strict

from __future__ import annotations

import argparse
import asyncio
import os
import shlex
import sys
from collections.abc import Callable
from enum import Enum
from pathlib import Path
from typing import NamedTuple

# Ensure sibling and source-relative imports resolve under `python -I` too.
_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (
    Path(__file__).resolve().parent,
    _REPO_ROOT / "src",
    _REPO_ROOT / "ci",
):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncBinaryHostClient,
    AsyncBinaryHostError,
    AsyncSoldrClient,
    AsyncSoldrError,
    AsyncSoldrOptions,
    SoldrCliRequest,
    SoldrVersionJsonRequest,
    SoldrVersionRequest,
    StdioMode,
)
from release_artifacts import (  # noqa: E402  # pylint: disable=wrong-import-position
    normalized_release_version,
    version_json_status,
)


def _make_binary_host_client() -> AsyncBinaryHostClient:
    return AsyncBinaryHostClient()


class MuslBinarySmokeError(RuntimeError):
    """The standalone musl binary is missing or violates its CLI contract."""


def binary_path(target: str, binary: str, target_dir: Path) -> Path:
    return target_dir / target / "release" / binary


def expected_version(version: str) -> str:
    return normalized_release_version(version)


def version_problem(output: str) -> str | None:
    if output.startswith("soldr "):
        return None
    return (
        "musl binary's 'soldr --version' output did not start with 'soldr ' "
        "— likely shipping a stub binary (soldr#1140)."
    )


class _VersionJsonStatus(Enum):
    OK = "ok"
    EMPTY = "empty"
    MISMATCH = "mismatch"
    INVALID = "invalid"


# stringly: edge
def _parse_version_json_status(raw: str | None) -> _VersionJsonStatus:
    if raw is None:
        return _VersionJsonStatus.OK
    for member in _VersionJsonStatus:
        if member.value == raw:
            return member
    return _VersionJsonStatus.INVALID


def version_json_problem(output: str, expected: str) -> str | None:
    status = _parse_version_json_status(version_json_status(output, expected))
    if status is _VersionJsonStatus.EMPTY:
        return (
            "musl binary's 'soldr version --json' produced empty stdout (soldr#1202)."
        )
    if status in (_VersionJsonStatus.MISMATCH, _VersionJsonStatus.INVALID):
        return (
            "musl binary's 'soldr version --json' output does not include "
            f"soldr_version={expected} (soldr#1202)."
        )
    return None


def _run_soldr_probe(path: Path, request: SoldrCliRequest) -> str:
    client = AsyncSoldrClient(AsyncSoldrOptions(program=str(path)))
    argv = client.manifest.render(request).argv
    try:
        completed = asyncio.run(client.execute(request, check=True))
    except AsyncSoldrError as error:
        raise MuslBinarySmokeError(
            f"musl binary CLI probe failed ({shlex.join(argv)}):\n{error.detail}"
        ) from error
    return completed.stdout


def print_file_metadata(
    path: Path,
    *,
    make_client: Callable[[], AsyncBinaryHostClient] = _make_binary_host_client,
) -> None:
    """Print file(1) diagnostics without making that optional tool a prerequisite."""
    try:
        asyncio.run(make_client().file_metadata(path, stdio_mode=StdioMode.INHERIT))
    except (AsyncBinaryHostError, OSError) as error:
        print(f"musl binary smoke: could not run file(1): {error}", file=sys.stderr)


def smoke_binary(
    *,
    target: str,
    binary: str,
    expected: str,
    target_dir: Path,
    print_metadata: Callable[[Path], None] = print_file_metadata,
) -> None:
    path = binary_path(target, binary, target_dir)
    if not path.is_file() or not os.access(path, os.X_OK):
        raise MuslBinarySmokeError(f"missing executable release binary: {path}")
    print_metadata(path)
    version_output = _run_soldr_probe(path, SoldrVersionRequest())
    problem = version_problem(version_output)
    if problem:
        raise MuslBinarySmokeError(problem)
    print(f"musl smoke test — soldr --version output: {version_output.strip()}")

    json_output = _run_soldr_probe(path, SoldrVersionJsonRequest())
    problem = version_json_problem(json_output, expected)
    if problem:
        raise MuslBinarySmokeError(problem)
    print(f"musl smoke test — soldr version --json output: {json_output.strip()}")


class _CliArgs(NamedTuple):
    target: str
    binary: str
    expected_version: str
    target_dir: Path


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _CliArgs:
    raw = parser.parse_args(argv)
    if (
        not isinstance(raw.target, str)
        or not isinstance(raw.binary, str)
        or not isinstance(raw.expected_version, str)
        or not isinstance(raw.target_dir, Path)
    ):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(
        target=raw.target,
        binary=raw.binary,
        expected_version=raw.expected_version,
        target_dir=raw.target_dir,
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", required=True)
    parser.add_argument("--binary", required=True)
    parser.add_argument("--expected-version", required=True)
    parser.add_argument("--target-dir", type=Path, default=Path("target"))
    args = _parse_cli_args(parser, argv)
    try:
        smoke_binary(
            target=args.target,
            binary=args.binary,
            expected=expected_version(args.expected_version),
            target_dir=args.target_dir,
        )
    except (MuslBinarySmokeError, OSError) as error:
        print(str(error), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
