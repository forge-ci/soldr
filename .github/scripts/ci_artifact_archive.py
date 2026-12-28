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
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

DEFAULT_ZSTD_LEVEL = 9
# 2^27 = 128 MiB: libzstd's default ZSTD_WINDOWLOG_LIMIT_DEFAULT, so every
# standard decoder (cargo-nextest, zstd -d, Windows bsdtar, tar --zstd) reads
# it with no extra flags while deduplicating statically-linked Rust test
# binaries across nextest archives (soldr#4544).
DEFAULT_LONG_WINDOW_LOG = 27
WINDOWS_SYSTEM_TAR = Path(r"C:\Windows\System32\tar.exe")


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
    cmd = [
        str(soldr_bin),
        "archive",
        "--stage-dir",
        str(stage_dir),
        "--output",
        str(output),
        "--zstd-level",
        str(zstd_level),
    ]
    with tempfile.TemporaryFile(mode="w+", encoding="utf-8") as log:
        result = subprocess.run(
            cmd,
            stdout=log,
            stderr=subprocess.STDOUT,
            check=False,
        )
        log.seek(0)
        combined = log.read()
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
    tar_proc = subprocess.Popen(
        ["tar", "-cf", "-", "-C", str(stage_dir), "."],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    assert tar_proc.stdout is not None
    zstd_proc = subprocess.Popen(
        ["zstd", f"-{zstd_level}", "-T0", "-f", "-q", "-o", str(output)],
        stdin=tar_proc.stdout,
        stderr=subprocess.PIPE,
    )
    tar_proc.stdout.close()
    _, zstd_err = zstd_proc.communicate()
    _, tar_err = tar_proc.communicate()
    if tar_proc.returncode != 0:
        raise CiArtifactArchiveError(
            f"tar failed (exit {tar_proc.returncode}): "
            f"{tar_err.decode('utf-8', errors='replace').strip()}"
        )
    if zstd_proc.returncode != 0:
        raise CiArtifactArchiveError(
            f"zstd failed (exit {zstd_proc.returncode}): "
            f"{zstd_err.decode('utf-8', errors='replace').strip()}"
        )


def pack(
    *,
    stage_dir: Path,
    output: Path,
    zstd_level: int = DEFAULT_ZSTD_LEVEL,
    soldr_bin: Path | None = None,
) -> Path:
    """Compress ``stage_dir`` into a `.tar.zst` archive at ``output``."""
    if not stage_dir.is_dir():
        raise CiArtifactArchiveError(f"stage directory not found: {stage_dir}")
    output.parent.mkdir(parents=True, exist_ok=True)
    raw_bytes = directory_bytes(stage_dir)
    started = time.monotonic()

    backend = "tar+zstd"
    if soldr_bin is not None and soldr_bin.is_file():
        if _pack_with_soldr(soldr_bin, stage_dir, output, zstd_level):
            backend = "soldr-archive"
        else:
            _pack_with_tar_zstd(stage_dir, output, zstd_level)
    else:
        _pack_with_tar_zstd(stage_dir, output, zstd_level)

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


# stringly: edge
def _is_win32_platform(name: str) -> bool:
    return name == "win32"


def _extraction_commands(
    archive: Path,
    dest: Path,
    *,
    platform: str | None = None,
    windows_system_tar: Path = WINDOWS_SYSTEM_TAR,
) -> list[list[str]]:
    """Return ordered tar extraction commands for the current platform."""
    current_platform = platform if platform is not None else sys.platform
    commands: list[list[str]] = []
    if _is_win32_platform(current_platform) and windows_system_tar.is_file():
        # Windows 11 / Server 2025 ship bsdtar with built-in libzstd support.
        # Git Bash's MSYS2 tar precedes System32 on PATH and fails when
        # zstd.exe is absent (for example on windows-11-arm).
        commands.append([str(windows_system_tar), "-xf", str(archive), "-C", str(dest)])
    commands.append(["tar", "--zstd", "-xf", str(archive), "-C", str(dest)])
    commands.append(
        [
            "tar",
            "--use-compress-program=unzstd",
            "-xf",
            str(archive),
            "-C",
            str(dest),
        ]
    )
    return commands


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
    errors: list[str] = []
    extracted = False

    for cmd in _extraction_commands(
        archive, dest, platform=platform, windows_system_tar=windows_system_tar
    ):
        try:
            result = subprocess.run(cmd, check=False, timeout=300)
        except OSError as exc:
            errors.append(f"{cmd[0]}: {exc}")
            continue
        if result.returncode == 0:
            extracted = True
            break
        errors.append(f"{' '.join(cmd)} -> exit {result.returncode}")

    if not extracted:
        intermediate = archive.with_name(archive.name + ".tar")
        try:
            zstd_res = subprocess.run(
                ["zstd", "-d", "-f", "-q", "-o", str(intermediate), str(archive)],
                check=False,
                timeout=300,
            )
            if zstd_res.returncode != 0:
                errors.append(f"zstd -d -> exit {zstd_res.returncode}")
                raise CiArtifactArchiveError(
                    f"failed to unpack {archive}: {'; '.join(errors)}"
                )
            tar_res = subprocess.run(
                ["tar", "-xf", str(intermediate), "-C", str(dest)],
                check=False,
                timeout=300,
            )
            if tar_res.returncode != 0:
                errors.append(f"tar -xf -> exit {tar_res.returncode}")
                raise CiArtifactArchiveError(
                    f"failed to unpack {archive}: {'; '.join(errors)}"
                )
        finally:
            intermediate.unlink(missing_ok=True)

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
    enc_cmd = ["zstd", f"-{zstd_level}"]
    if long_window_log > 0:
        enc_cmd.append(f"--long={long_window_log}")
    enc_cmd.extend(["-T0", "-f", "-q", "-o", str(recompressed)])
    mode_label = (
        f"zstd -{zstd_level} --long={long_window_log} -T0"
        if long_window_log > 0
        else f"zstd -{zstd_level} -T0"
    )
    try:
        dec_proc = subprocess.Popen(
            ["zstd", "-d", "-c", str(archive)],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        assert dec_proc.stdout is not None
        enc_proc = subprocess.Popen(
            enc_cmd,
            stdin=dec_proc.stdout,
            stderr=subprocess.PIPE,
        )
        dec_proc.stdout.close()
        _, enc_err = enc_proc.communicate()
        _, dec_err = dec_proc.communicate()
        if dec_proc.returncode != 0:
            raise CiArtifactArchiveError(
                f"zstd -d failed (exit {dec_proc.returncode}): "
                f"{dec_err.decode('utf-8', errors='replace').strip()}"
            )
        if enc_proc.returncode != 0:
            raise CiArtifactArchiveError(
                f"zstd -{zstd_level} failed (exit {enc_proc.returncode}): "
                f"{enc_err.decode('utf-8', errors='replace').strip()}"
            )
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


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    try:
        if args.command == "pack":
            pack(
                stage_dir=args.stage_dir,
                output=args.output,
                zstd_level=args.zstd_level,
                soldr_bin=args.soldr_bin,
            )
        elif args.command == "unpack":
            unpack(
                archive=args.archive,
                dest=args.dest,
                if_exists=args.if_exists,
                remove_archive=args.remove_archive,
            )
        elif args.command == "recompress":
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
