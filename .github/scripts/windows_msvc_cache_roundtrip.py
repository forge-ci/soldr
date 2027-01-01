#!/usr/bin/env python3
"""Force and validate a warm zccache restore for Windows MSVC CI outputs."""

# pyright: strict

from __future__ import annotations

import argparse
import asyncio
import os
import shlex
import stat
import sys
from collections.abc import Callable
from enum import Enum
from pathlib import Path
from typing import NamedTuple, Protocol

# Use regular-file capture without an installed Python dependency.
_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (_REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncArchiveClient,
    AsyncArchiveError,
    AsyncSoldrClient,
    SoldrBuildRequest,
    SoldrCargoClean,
    SoldrCargoNextestArchive,
    SoldrCargoRequest,
    SoldrCliRequest,
    StdioMode,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position


def _make_archive_client() -> AsyncArchiveClient:
    return AsyncArchiveClient()


FIRST_PARTY_PACKAGES = (
    "soldr-cli",
    "soldr-core",
    "soldr-fetch",
    "soldr-cache",
    "soldr-daemon",
)


def run_soldr(request: SoldrCliRequest) -> None:
    client = AsyncSoldrClient()
    argv = client.manifest.render(request).argv
    print("+", shlex.join(argv), flush=True)
    asyncio.run(client.execute(request, stdio_mode=StdioMode.INHERIT, check=True))


def clean_first_party(*, target: str, profile: str) -> None:
    run_soldr(
        SoldrCargoRequest(
            subcommand=SoldrCargoClean(
                packages=FIRST_PARTY_PACKAGES, target=target, profile=profile
            )
        )
    )


def validate_pe(path: Path, *, context: str) -> None:
    if not path.is_file() or path.stat().st_size < 2:
        raise SystemExit(f"{context} did not produce {path}")
    if path.read_bytes()[:2] != b"MZ":
        raise SystemExit(f"{context} produced a non-PE artifact at {path}")
    print(f"{context}: valid PE artifact {path} ({path.stat().st_size} bytes)")


def archive_members(path: Path) -> list[str]:
    if not path.is_file() or path.stat().st_size == 0:
        raise SystemExit(f"nextest archive is missing or empty: {path}")
    try:
        members = list(asyncio.run(_make_archive_client().list_tar_members(path)))
    except AsyncArchiveError as exc:
        raise SystemExit(f"failed to list nextest archive {path}: {exc}") from exc
    if not any(member.lower().endswith(".exe") for member in members):
        raise SystemExit(
            f"nextest archive contains no Windows .exe test artifact: {path}"
        )
    return members


class CleanFirstParty(Protocol):
    def __call__(self, *, target: str, profile: str) -> None: ...


class SoldrRunner(Protocol):
    def __call__(self, request: SoldrCliRequest) -> None: ...


def build_roundtrip(
    *,
    target: str,
    profile: str,
    clean: CleanFirstParty = clean_first_party,
    run: SoldrRunner = run_soldr,
) -> None:
    artifact = Path("target") / target / profile / "soldr.exe"
    validate_pe(artifact, context="cold cached build")
    clean(target=target, profile=profile)
    if artifact.exists():
        raise SystemExit(
            f"cargo clean left the warm-restore probe in place: {artifact}"
        )
    run(
        SoldrBuildRequest(
            profile=profile,
            target=target,
            packages=("soldr-cli",),
            bin_name="soldr",
        )
    )
    validate_pe(artifact, context="warm cached rebuild")


def archive_roundtrip(
    *,
    target: str,
    profile: str,
    archive: Path,
    clean: CleanFirstParty = clean_first_party,
    run: SoldrRunner = run_soldr,
    list_members: Callable[[Path], list[str]] = archive_members,
) -> None:
    members = list_members(archive)
    print(f"cold cached archive: {len(members)} members including Windows executables")

    # Cleaning first-party test outputs also removes Stage B's validated CLI.
    # Preserve that exact PE while forcing nextest to request every test output
    # from zccache again; Stage D packages it after this probe.
    soldr_artifact = Path("target") / target / profile / "soldr.exe"
    saved_soldr = soldr_artifact.read_bytes()
    saved_mode = stat.S_IMODE(soldr_artifact.stat().st_mode)
    clean(target=target, profile=profile)
    archive.unlink()
    run(
        SoldrCargoRequest(
            subcommand=SoldrCargoNextestArchive(
                cargo_profile=profile,
                target=target,
                workspace=True,
                archive_file=archive,
                archive_format="tar-zst",
            )
        )
    )
    members = list_members(archive)
    print(f"warm cached archive: {len(members)} members including Windows executables")
    if not soldr_artifact.exists():
        soldr_artifact.parent.mkdir(parents=True, exist_ok=True)
        soldr_artifact.write_bytes(saved_soldr)
        os.chmod(soldr_artifact, saved_mode)
    validate_pe(soldr_artifact, context="preserved Stage B")


class _RoundtripPhase(Enum):
    BUILD = "build"
    ARCHIVE = "archive"


class _CliArgs(NamedTuple):
    phase: _RoundtripPhase
    target: str
    profile: str
    archive: Path | None


def _parse_cli_args(parser: argparse.ArgumentParser) -> _CliArgs:
    raw = parser.parse_args()
    if (
        not isinstance(raw.phase, str)
        or not isinstance(raw.target, str)
        or not isinstance(raw.profile, str)
        or not isinstance(raw.archive, Path | None)
    ):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(
        phase=_RoundtripPhase(raw.phase),
        target=raw.target,
        profile=raw.profile,
        archive=raw.archive,
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--phase", required=True, choices=("build", "archive"))
    parser.add_argument("--target", required=True)
    parser.add_argument("--profile", required=True)
    parser.add_argument("--archive", type=Path)
    args = _parse_cli_args(parser)

    if not args.target.endswith("-pc-windows-msvc"):
        raise SystemExit(f"cache roundtrip only supports Windows MSVC: {args.target}")
    if not _env.get(EnvKey.ZCCACHE_CACHE_DIR):
        raise SystemExit("ZCCACHE_CACHE_DIR must select the job-local cache")

    if args.phase is _RoundtripPhase.BUILD:
        build_roundtrip(target=args.target, profile=args.profile)
    else:
        if args.archive is None:
            parser.error("--archive is required for --phase archive")
        archive_roundtrip(
            target=args.target, profile=args.profile, archive=args.archive
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
