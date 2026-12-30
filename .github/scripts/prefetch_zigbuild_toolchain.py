#!/usr/bin/env python3
"""Stage the verified Zig toolchain for the zero-dependency baseline.

Replaces the inline ``python3 -c`` JSON parsing and raw ``tar -xaf`` block in
``.github/workflows/baseline-zero-deps.yml`` (soldr#5719, soldr#5511).
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import os
import shutil
import stat
import sys
import tarfile
import tempfile
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path, PurePosixPath
from typing import NamedTuple, cast

_SCRIPTS_DIR = Path(__file__).resolve().parent
_REPO_ROOT = _SCRIPTS_DIR.parents[1]
for _p in (_SCRIPTS_DIR, _REPO_ROOT / "src"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

import download_catalogued_asset  # noqa: E402  # pylint: disable=wrong-import-position
import toolchain_asset_query  # noqa: E402  # pylint: disable=wrong-import-position

_DRIVE_COLON = ":"
_ZIGBUILD_EXTRAS: tuple[str, ...] = ("gnu", "musl")
_CARGO_ZIGBUILD_NAMES: frozenset[str] = frozenset({"cargo-zigbuild"})


class CatalogueMetadata(dict[str, object]):
    """Boundary JSON object returned by ``toolchain_asset_query``."""


@dataclass(frozen=True)
class ZigbuildStageResult:
    """Installed paths produced by ``stage_zigbuild_toolchain``."""

    cargo_zigbuild: Path
    zig_binary: Path


def safe_relative_parts(name: str) -> tuple[str, ...] | None:
    """Validate an archive member path and return safe normalized POSIX parts."""
    normalized = name.replace("\\", "/")
    if normalized.startswith("/") or (
        len(normalized) >= 2 and normalized[1] == _DRIVE_COLON
    ):
        return None
    parts = tuple(
        part for part in PurePosixPath(normalized).parts if part not in ("", ".")
    )
    if any(part == ".." for part in parts):
        return None
    return parts


def extract_cargo_zigbuild(archive: Path, dest_dir: Path) -> Path:
    """Safely extract the ``cargo-zigbuild`` binary from ``archive`` into ``dest_dir``."""
    with tarfile.open(archive, mode="r:*") as handle:
        members = handle.getmembers()
        if any(
            safe_relative_parts(member.name) is None or member.issym() or member.islnk()
            for member in members
        ):
            raise ValueError(f"{archive.name}: unsafe tar member or link")
        for member in members:
            parts = safe_relative_parts(member.name)
            if (
                member.isfile()
                and parts is not None
                and parts
                and parts[-1] in _CARGO_ZIGBUILD_NAMES
            ):
                stream = handle.extractfile(member)
                if stream is None:
                    raise RuntimeError(f"failed to read {member.name} from {archive}")
                dest_dir.mkdir(parents=True, exist_ok=True)
                output = dest_dir / "cargo-zigbuild"
                output.write_bytes(stream.read())
                output.chmod(0o755)
                return output
    raise RuntimeError(f"cargo-zigbuild not found in {archive.name}")


def _extract_zig_symlink(
    member: tarfile.TarInfo, dest_root: Path, target: Path
) -> None:
    link_name = member.linkname.replace("\\", "/")
    if link_name.startswith("/") or (
        len(link_name) >= 2 and link_name[1] == _DRIVE_COLON
    ):
        raise ValueError(f"unsafe absolute symlink {member.linkname!r}")
    resolved = (target.parent / link_name).resolve()
    if not resolved.is_relative_to(dest_root):
        raise ValueError(f"symlink escapes destination: {member.linkname!r}")
    if target.exists() or target.is_symlink():
        target.unlink()
    os.symlink(member.linkname, target)


def _extract_zig_hardlink(
    member: tarfile.TarInfo, dest_root: Path, target: Path
) -> None:
    link_parts = safe_relative_parts(member.linkname)
    if link_parts is None or len(link_parts) <= 1:
        raise ValueError(f"unsafe hardlink {member.linkname!r}")
    link_target = dest_root.joinpath(*link_parts[1:])
    if not link_target.resolve().is_relative_to(dest_root):
        raise ValueError(f"hardlink escapes destination: {member.linkname!r}")
    if target.exists() or target.is_symlink():
        target.unlink()
    os.link(link_target, target)


def _extract_zig_member(
    handle: tarfile.TarFile,
    member: tarfile.TarInfo,
    dest_root: Path,
    stripped: tuple[str, ...],
) -> None:
    target = dest_root.joinpath(*stripped)
    if member.isdir():
        target.mkdir(parents=True, exist_ok=True)
        return
    target.parent.mkdir(parents=True, exist_ok=True)
    if member.isfile():
        stream = handle.extractfile(member)
        if stream is None:
            raise RuntimeError(f"failed to read {member.name}")
        with target.open("wb") as out:
            shutil.copyfileobj(stream, out)
        mode = member.mode & 0o777
        if mode:
            target.chmod(mode)
        return
    if member.issym():
        _extract_zig_symlink(member, dest_root, target)
        return
    if member.islnk():
        _extract_zig_hardlink(member, dest_root, target)


def extract_zig_tarball(archive: Path, zig_dest: Path) -> Path:
    """Safely extract ``archive`` into ``zig_dest`` stripping the leading directory."""
    zig_dest.mkdir(parents=True, exist_ok=True)
    dest_root = zig_dest.resolve()
    with tarfile.open(archive, mode="r:*") as handle:
        for member in handle.getmembers():
            parts = safe_relative_parts(member.name)
            if parts is None:
                raise ValueError(f"{archive.name}: unsafe member {member.name!r}")
            if len(parts) <= 1:
                continue
            _extract_zig_member(handle, member, dest_root, parts[1:])

    zig_bin = zig_dest / "zig"
    if not zig_bin.is_file() or not (zig_bin.stat().st_mode & stat.S_IXUSR):
        raise RuntimeError(f"zig binary missing or not executable at {zig_bin}")
    return zig_bin


def resolve_zigbuild_metadata(origin: str | None = None) -> CatalogueMetadata:
    """Query the soldr-toolchain catalogue for linux/x86 cargo-zigbuild (gnu then musl)."""
    resolver = cast(
        Callable[..., CatalogueMetadata],
        toolchain_asset_query.resolve_metadata,
    )
    last_error: SystemExit | None = None
    for extra in _ZIGBUILD_EXTRAS:
        try:
            return resolver(
                tool="cargo-zigbuild",
                origin=origin,
                tool_manifest_url_override=None,
                platform="linux",
                arch="x86",
                extra=extra,
                version="latest",
            )
        except SystemExit as exc:
            last_error = exc
    raise SystemExit(
        f"prefetch_zigbuild_toolchain.py: failed to resolve cargo-zigbuild: {last_error}"
    )


def stage_zigbuild_toolchain(
    *,
    dest_dir: Path,
    zig_archive: Path,
    origin: str | None = None,
) -> ZigbuildStageResult:
    """Download/verify cargo-zigbuild and extract both cargo-zigbuild and Zig."""
    dest_dir.mkdir(parents=True, exist_ok=True)
    metadata = resolve_zigbuild_metadata(origin=origin)
    filename = str(metadata["filename"])
    downloader = cast(
        Callable[[CatalogueMetadata, Path], object],
        download_catalogued_asset.download_verified,
    )
    with tempfile.TemporaryDirectory(prefix="soldr-zigbuild-") as tmp_raw:
        zigbuild_archive = Path(tmp_raw) / filename
        downloader(metadata, zigbuild_archive)
        cargo_zigbuild = extract_cargo_zigbuild(zigbuild_archive, dest_dir)
    zig_bin = extract_zig_tarball(zig_archive, dest_dir / "zig")
    return ZigbuildStageResult(cargo_zigbuild=cargo_zigbuild, zig_binary=zig_bin)


class CliArgs(NamedTuple):
    dest_dir: Path
    zig_archive: Path
    origin: str | None


def parse_cli(argv: list[str] | None = None) -> CliArgs:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dest-dir", type=Path, required=True)
    parser.add_argument("--zig-archive", type=Path, required=True)
    parser.add_argument("--origin", default=None)
    raw = parser.parse_args(argv)
    return CliArgs(
        dest_dir=raw.dest_dir,
        zig_archive=raw.zig_archive,
        origin=raw.origin,
    )


def main(argv: list[str] | None = None) -> int:
    args = parse_cli(argv)

    result = stage_zigbuild_toolchain(
        dest_dir=args.dest_dir,
        zig_archive=args.zig_archive,
        origin=args.origin,
    )
    print(f"staged {result.cargo_zigbuild} and {result.zig_binary}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
