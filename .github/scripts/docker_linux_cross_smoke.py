#!/usr/bin/env python3
"""Exercise the Windows-host Docker Linux cross-build surface (soldr#2319)."""

from __future__ import annotations

import argparse
import asyncio
import shutil
import struct
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import NamedTuple

_BOOT_ROOT = Path(__file__).resolve().parents[2]
for _p in (_BOOT_ROOT / "src", _BOOT_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncSoldrClient,
    AsyncSoldrOptions,
    SoldrBuildRequest,
    StdioMode,
)

from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position


@dataclass(frozen=True)
class ElfVerdict:
    ok: bool
    detail: str


def is_elf_amd64(path: Path) -> ElfVerdict:
    try:
        data = path.read_bytes()[:32]
    except OSError as exc:
        return ElfVerdict(False, f"cannot read {path}: {exc}")
    if len(data) < 20 or data[:4] != b"\x7fELF":
        return ElfVerdict(False, "missing ELF signature")
    if data[4:6] != b"\x02\x01":
        return ElfVerdict(False, "not a 64-bit little-endian ELF")
    if struct.unpack_from("<H", data, 18)[0] != 62:
        return ElfVerdict(False, "ELF machine is not x86-64")
    return ElfVerdict(True, "ELF64 x86-64")


class _CliArgs(NamedTuple):
    soldr: str
    fixture: Path
    target: str
    summary: Path | None


def _parse_cli_args(parser: argparse.ArgumentParser) -> _CliArgs:
    raw = parser.parse_args()
    if (
        not isinstance(raw.soldr, str)
        or not isinstance(raw.fixture, Path)
        or not isinstance(raw.target, str)
        or not isinstance(raw.summary, Path | None)
    ):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(
        soldr=raw.soldr,
        fixture=raw.fixture,
        target=raw.target,
        summary=raw.summary,
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--soldr", required=True)
    parser.add_argument("--fixture", required=True, type=Path)
    parser.add_argument("--target", default="x86_64-unknown-linux-gnu")
    parser.add_argument("--summary", type=Path)
    args = _parse_cli_args(parser)

    fixture = args.fixture.resolve()
    soldr_arg = Path(args.soldr)
    if soldr_arg.parent == Path("."):
        soldr = shutil.which(args.soldr)
        if soldr is None:
            parser.error(f"--soldr command not found on PATH: {args.soldr}")
    else:
        soldr = str(soldr_arg.resolve())
    client = AsyncSoldrClient(AsyncSoldrOptions(program=str(soldr), cwd=fixture))
    req = SoldrBuildRequest(target=args.target)
    command = list(client.manifest.render(req).argv)
    print(f"$ {' '.join(command)}  (cwd={fixture})", flush=True)
    result = asyncio.run(
        client.build(req, cwd=fixture, stdio_mode=StdioMode.INHERIT, check=False)
    )
    if result.returncode:
        return result.returncode or 1

    target_dir = Path(_env.get(EnvKey.CARGO_TARGET_DIR, fixture / "target"))
    binary = target_dir / args.target / "debug" / "docker-cross-c"
    verdict = is_elf_amd64(binary)
    report = (
        "## Windows-host Docker Linux cross smoke\n\n"
        f"- target: `{args.target}`\n"
        f"- fixture: `{fixture.name}` (C + C++)\n"
        f"- output: `{binary}`\n"
        f"- verdict: {'OK' if verdict.ok else 'FAIL'} — {verdict.detail}\n"
    )
    print(report)
    if args.summary:
        args.summary.open("a", encoding="utf-8").write(report)
    return 0 if verdict.ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
