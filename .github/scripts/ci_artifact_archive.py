#!/usr/bin/env python3
"""Pack, unpack, and recompress zstd CI artifacts (forge-ci/gh-runner#558).

GitHub Actions `actions/upload-artifact` with `compression-level: 0` skips
single-threaded Node.js zlib framing. On self-hosted runners behind a narrow
WAN uplink, any uncompressed payload inside a `compression-level: 0` zip pays
3-4x unnecessary wire time.

This helper pre-compresses CI artifact staging directories (such as
`soldr-ci-bootstrap-linux-gnu` and `dist/package/`) at multi-threaded zstd
level 9 before upload — preferring Soldr's native multi-threaded in-process
`soldr archive --stage-dir ... --zstd-level 9` encoder and falling back to
`tar | zstd -9 -T0` when an older driver without `--zstd-level` is in use —
and unpacks them portably across Linux, macOS, and Windows (including
`windows-11-arm`, which ships Windows's libarchive `tar.exe` with native zstd
support even when `zstd.exe` is not on PATH).
"""

# pyright: strict

from __future__ import annotations

import argparse
import asyncio
import os
import shutil
import sys
import time
from pathlib import Path
from typing import NamedTuple, Protocol

_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (_REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    DEFAULT_WINDOWS_SYSTEM_TAR,
    AsyncArchiveClient,
    AsyncArchiveError,
    AsyncArchiveManifest,
    AsyncSoldrClient,
    AsyncSoldrOptions,
    ExtractTarZstStrategyRequest,
    StdioMode,
    extraction_strategies_for_platform,
)

DEFAULT_ZSTD_LEVEL = 9
# 2^27 = 128 MiB: libzstd's default ZSTD_WINDOWLOG_LIMIT_DEFAULT, so every
# standard decoder (cargo-nextest, zstd -d, Windows bsdtar, tar --zstd) reads
# it with no extra flags while deduplicating statically-linked Rust test
# binaries across nextest archives (soldr#4544).
DEFAULT_LONG_WINDOW_LOG = 27
WINDOWS_SYSTEM_TAR = DEFAULT_WINDOWS_SYSTEM_TAR


def _make_archive_client() -> AsyncArchiveClient:
    return AsyncArchiveClient()


class CiArtifactArchiveError(RuntimeError):
    """Raised when packing, unpacking, or recompressing a CI artifact fails."""


def directory_bytes(root: Path) -> int:
    """Return total byte size of all regular files beneath ``root``."""
    total = 0
    for dirpath, _dirnames, filenames in os.walk(root):
        base = Path(dirpath)
        for name in filenames:
            path = base / name
            if path.is_file():
                total += path.stat().st_size
    return total


def _pack_with_soldr(
    soldr_bin: Path, stage_dir: Path, output: Path, zstd_level: int
) -> bool:
    """Try Soldr's built-in multi-threaded archive encoder.

    Returns False only when ``soldr_bin`` predates `--zstd-level` so the caller
    can fall back to `tar | zstd`. Other failures raise immediately.
    """
    client = AsyncSoldrClient(AsyncSoldrOptions(program=str(soldr_bin)))
    result = asyncio.run(
        client.archive_pack(
            stage_dir,
            output,
            zstd_level=zstd_level,
            stdio_mode=StdioMode.MERGE_STDERR,
            check=False,
        )
    )
    combined = result.stdout + result.stderr
    if result.returncode == 0:
        if combined.strip():
            print(combined.strip())
        return True
    if "unexpected argument '--zstd-level'" in combined:
        print(
            f"ci_artifact_archive: {soldr_bin} does not support --zstd-level; "
            "falling back to tar | zstd",
            file=sys.stderr,
        )
        return False
    raise CiArtifactArchiveError(
        f"soldr archive failed (exit {result.returncode}): {combined.strip()}"
    )


def _pack_with_tar_zstd(stage_dir: Path, output: Path, zstd_level: int) -> None:
    """Stream ``stage_dir`` through ``tar | zstd -<level> -T0``."""
    if shutil.which("zstd") is None:
        raise CiArtifactArchiveError(
            "zstd is not on PATH and no --soldr-bin with --zstd-level was usable"
        )
    try:
        asyncio.run(
            _make_archive_client().pack_tar_zst(
                stage_dir, output, zstd_level=zstd_level
            )
        )
    except AsyncArchiveError as exc:
        raise CiArtifactArchiveError(str(exc)) from exc


class TarZstdPacker(Protocol):
    def __call__(self, stage_dir: Path, output: Path, zstd_level: int, /) -> None: ...


def pack(
    *,
    stage_dir: Path,
    output: Path,
    zstd_level: int = DEFAULT_ZSTD_LEVEL,
    soldr_bin: Path | None = None,
    tar_zstd: TarZstdPacker | None = None,
) -> Path:
    """Compress ``stage_dir`` into a `.tar.zst` archive at ``output``.

    ``tar_zstd`` is read at call time. It is the fallback packer; CI passes none.
    A packer that writes nothing still fails the "archive was not written" check.
    """
    if not stage_dir.is_dir():
        raise CiArtifactArchiveError(f"stage directory not found: {stage_dir}")
    output.parent.mkdir(parents=True, exist_ok=True)
    raw_bytes = directory_bytes(stage_dir)
    started = time.monotonic()
    pack_tar_zstd = _pack_with_tar_zstd if tar_zstd is None else tar_zstd

    backend = "tar+zstd"
    if soldr_bin is not None and soldr_bin.is_file():
        if _pack_with_soldr(soldr_bin, stage_dir, output, zstd_level):
            backend = "soldr-archive"
        else:
            pack_tar_zstd(stage_dir, output, zstd_level)
    else:
        pack_tar_zstd(stage_dir, output, zstd_level)

    if not output.is_file() or output.stat().st_size == 0:
        raise CiArtifactArchiveError(f"archive was not written: {output}")
    compressed_bytes = output.stat().st_size
    elapsed = time.monotonic() - started
    ratio = raw_bytes / compressed_bytes if compressed_bytes else 0.0
    print(
        f"packed {output} via {backend} (zstd -{zstd_level}): "
        f"{raw_bytes / (1024 * 1024):.1f} MiB -> "
        f"{compressed_bytes / (1024 * 1024):.1f} MiB "
        f"({ratio:.2f}x) in {elapsed:.1f}s"
    )
    return output


def extraction_commands(
    archive: Path,
    dest: Path,
    *,
    platform: str | None = None,
    windows_system_tar: Path = WINDOWS_SYSTEM_TAR,
) -> list[list[str]]:
    """Return ordered tar extraction commands rendered by ``AsyncArchiveManifest``."""
    manifest = AsyncArchiveManifest()
    strategies = extraction_strategies_for_platform(
        platform=platform, windows_system_tar=windows_system_tar
    )
    return [
        list(
            manifest.render_single(
                ExtractTarZstStrategyRequest(
                    archive=archive,
                    dest=dest,
                    strategy=strategy,
                    windows_system_tar=windows_system_tar,
                )
            ).argv
        )
        for strategy in strategies
    ]


_extraction_commands = extraction_commands


def unpack(
    *,
    archive: Path,
    dest: Path,
    if_exists: bool = False,
    remove_archive: bool = False,
    platform: str | None = None,
    windows_system_tar: Path = WINDOWS_SYSTEM_TAR,
) -> bool:
    """Extract a `.tar.zst` archive into ``dest`` across Linux/macOS/Windows."""
    if not archive.is_file():
        if if_exists:
            print(f"ci_artifact_archive: {archive} absent; skipping unpack")
            return False
        raise CiArtifactArchiveError(f"archive not found: {archive}")

    dest.mkdir(parents=True, exist_ok=True)
    started = time.monotonic()
    try:
        asyncio.run(
            _make_archive_client().unpack_tar_zst(
                archive,
                dest,
                platform=platform,
                windows_system_tar=windows_system_tar,
                deadline_secs=300.0,
            )
        )
    except AsyncArchiveError as exc:
        raise CiArtifactArchiveError(str(exc)) from exc

    elapsed = time.monotonic() - started
    archive_bytes = archive.stat().st_size
    if remove_archive:
        archive.unlink()
    print(
        f"unpacked {archive} ({archive_bytes / (1024 * 1024):.1f} MiB) "
        f"into {dest} in {elapsed:.1f}s"
    )
    return True


def recompress(
    *,
    archive: Path,
    zstd_level: int = DEFAULT_ZSTD_LEVEL,
    long_window_log: int = DEFAULT_LONG_WINDOW_LOG,
) -> Path:
    """Recompress an existing `.tar.zst` in place using multi-threaded zstd.

    When ``long_window_log > 0`` (default 27 = 128 MiB, libzstd's default
    decoder window limit), enables long-distance matching (``--long=<N>``) so
    consecutive statically-linked Rust test binaries in a nextest archive
    deduplicate across each other (soldr#4544).
    """
    if not archive.is_file():
        raise CiArtifactArchiveError(f"archive not found: {archive}")
    if shutil.which("zstd") is None:
        print(
            f"ci_artifact_archive: zstd not on PATH; keeping {archive} as-is",
            file=sys.stderr,
        )
        return archive

    before_bytes = archive.stat().st_size
    started = time.monotonic()
    recompressed = archive.with_name(archive.name + ".recompress.tmp")
    mode_label = (
        f"zstd -{zstd_level} --long={long_window_log} -T0"
        if long_window_log > 0
        else f"zstd -{zstd_level} -T0"
    )
    try:
        try:
            asyncio.run(
                _make_archive_client().recompress_zst(
                    archive,
                    recompressed,
                    zstd_level=zstd_level,
                    long_window_log=long_window_log,
                )
            )
        except AsyncArchiveError as exc:
            raise CiArtifactArchiveError(str(exc)) from exc
        after_bytes = recompressed.stat().st_size
        elapsed = time.monotonic() - started
        if after_bytes < before_bytes:
            recompressed.replace(archive)
            saved_mib = (before_bytes - after_bytes) / (1024 * 1024)
            print(
                f"recompressed {archive} ({mode_label}): "
                f"{before_bytes / (1024 * 1024):.1f} MiB -> "
                f"{after_bytes / (1024 * 1024):.1f} MiB "
                f"(saved {saved_mib:.1f} MiB) in {elapsed:.1f}s"
            )
        else:
            recompressed.unlink(missing_ok=True)
            print(
                f"recompress {archive}: kept original "
                f"({before_bytes / (1024 * 1024):.1f} MiB <= "
                f"{after_bytes / (1024 * 1024):.1f} MiB) in {elapsed:.1f}s"
            )
    finally:
        recompressed.unlink(missing_ok=True)
    return archive


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)

    pack_parser = subparsers.add_parser(
        "pack", help="Compress a staging dir to .tar.zst"
    )
    pack_parser.add_argument("--stage-dir", type=Path, required=True)
    pack_parser.add_argument("--output", type=Path, required=True)
    pack_parser.add_argument("--zstd-level", type=int, default=DEFAULT_ZSTD_LEVEL)
    pack_parser.add_argument("--soldr-bin", type=Path, default=None)

    unpack_parser = subparsers.add_parser("unpack", help="Extract a .tar.zst archive")
    unpack_parser.add_argument("--archive", type=Path, required=True)
    unpack_parser.add_argument("--dest", type=Path, required=True)
    unpack_parser.add_argument("--if-exists", action="store_true")
    unpack_parser.add_argument("--remove-archive", action="store_true")

    recomp_parser = subparsers.add_parser(
        "recompress", help="Recompress an existing .tar.zst at higher zstd level"
    )
    recomp_parser.add_argument("--archive", type=Path, required=True)
    recomp_parser.add_argument("--zstd-level", type=int, default=DEFAULT_ZSTD_LEVEL)
    recomp_parser.add_argument(
        "--long-window-log",
        type=int,
        default=DEFAULT_LONG_WINDOW_LOG,
        help=(
            "zstd --long=N window log for cross-binary dedup "
            "(0 disables; default 27 = 128 MiB)"
        ),
    )

    return parser


class _PackArgs(NamedTuple):
    stage_dir: Path
    output: Path
    zstd_level: int
    soldr_bin: Path | None


class _UnpackArgs(NamedTuple):
    archive: Path
    dest: Path
    if_exists: bool
    remove_archive: bool


class _RecompressArgs(NamedTuple):
    archive: Path
    zstd_level: int
    long_window_log: int


def parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _PackArgs | _UnpackArgs | _RecompressArgs:
    raw = parser.parse_args(argv)
    if raw.command == "pack":
        return _PackArgs(
            stage_dir=raw.stage_dir,
            output=raw.output,
            zstd_level=raw.zstd_level,
            soldr_bin=raw.soldr_bin,
        )
    if raw.command == "unpack":
        return _UnpackArgs(
            archive=raw.archive,
            dest=raw.dest,
            if_exists=raw.if_exists,
            remove_archive=raw.remove_archive,
        )
    if raw.command == "recompress":
        return _RecompressArgs(
            archive=raw.archive,
            zstd_level=raw.zstd_level,
            long_window_log=raw.long_window_log,
        )
    return parser.error("unknown subcommand")


def main(argv: list[str] | None = None) -> int:
    args = parse_cli_args(build_parser(), argv)
    try:
        if isinstance(args, _PackArgs):
            pack(
                stage_dir=args.stage_dir,
                output=args.output,
                zstd_level=args.zstd_level,
                soldr_bin=args.soldr_bin,
            )
        elif isinstance(args, _UnpackArgs):
            unpack(
                archive=args.archive,
                dest=args.dest,
                if_exists=args.if_exists,
                remove_archive=args.remove_archive,
            )
        else:
            recompress(
                archive=args.archive,
                zstd_level=args.zstd_level,
                long_window_log=args.long_window_log,
            )
    except (CiArtifactArchiveError, OSError) as exc:
        print(str(exc), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
