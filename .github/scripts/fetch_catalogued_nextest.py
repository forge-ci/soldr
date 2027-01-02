#!/usr/bin/env python3
"""Download and verify the target-native cargo-nextest catalog asset.

This helper is intentionally independent of soldr's runtime resolver. The
Linux cross-builder uses it to package the executable that the native
target-run worker will invoke, so a missing row or checksum mismatch is a
producer-contract failure rather than a reason to query live release APIs.
"""

# pyright: strict

from __future__ import annotations

import argparse
import hashlib
import json
import shutil
import sys
import tarfile
import tempfile
import zipfile
from dataclasses import dataclass
from pathlib import Path
from typing import NamedTuple, Protocol, cast

_BOOT_ROOT = Path(__file__).resolve().parents[2]
for _p in (Path(__file__).resolve().parent, _BOOT_ROOT / "src", _BOOT_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
# pylint: disable-next=wrong-import-position,wrong-import-order
from _ci_domain import is_windows_host  # noqa: E402
from _tools.targets import TargetTriple, try_parse_target_triple  # noqa: E402
from download_catalogued_asset import (  # noqa: E402
    AssetMetadata,
)
from download_catalogued_asset import (  # noqa: E402
    download_verified as materialize_asset,
)
from toolchain_asset_query import ResolvedMetadata, resolve_metadata  # noqa: E402

CARGO_NEXTEST_RELEASE_PREFIX = "cargo-nextest-"
_LATEST_TAGS = frozenset({"", "latest"})
_DRIVE_COLON = ":"
_NEXTEST_NAMES = frozenset({"cargo-nextest", "cargo-nextest.exe"})


@dataclass(frozen=True)
class CatalogueQuery:
    """The `(platform, arch, extra)` selector of a catalogue row."""

    platform: str
    arch: str
    extra: str | None


_NEXTEST_QUERY_TABLE: dict[TargetTriple, CatalogueQuery] = {
    TargetTriple.X86_64_UNKNOWN_LINUX_GNU: CatalogueQuery("linux", "x86", "gnu"),
    TargetTriple.AARCH64_UNKNOWN_LINUX_GNU: CatalogueQuery("linux", "arm", "gnu"),
    TargetTriple.X86_64_UNKNOWN_LINUX_MUSL: CatalogueQuery("linux", "x86", "musl"),
    TargetTriple.AARCH64_UNKNOWN_LINUX_MUSL: CatalogueQuery("linux", "arm", "musl"),
    TargetTriple.X86_64_APPLE_DARWIN: CatalogueQuery("mac", "x86", None),
    TargetTriple.AARCH64_APPLE_DARWIN: CatalogueQuery("mac", "arm", None),
    TargetTriple.X86_64_PC_WINDOWS_MSVC: CatalogueQuery("windows", "x86", "msvc"),
    # nextest is a host tool. The published Windows x64 executable runs
    # the GNU-target test archive just as it runs the MSVC-target archive.
    TargetTriple.X86_64_PC_WINDOWS_GNU: CatalogueQuery("windows", "x86", "msvc"),
    TargetTriple.AARCH64_PC_WINDOWS_MSVC: CatalogueQuery("windows", "arm", "msvc"),
}


def query_for_target(target: str) -> CatalogueQuery:
    parsed = try_parse_target_triple(target)
    if parsed is None:
        raise SystemExit(f"no cargo-nextest catalogue mapping for target {target}")
    try:
        return _NEXTEST_QUERY_TABLE[parsed]
    except KeyError as exc:
        raise SystemExit(
            f"no cargo-nextest catalogue mapping for target {target}"
        ) from exc


def canonical_catalogue_version(version: str) -> str:
    """Return the semantic release key used by the soldr-toolchain catalog."""
    if version in _LATEST_TAGS:
        return version
    return version.removeprefix(CARGO_NEXTEST_RELEASE_PREFIX).removeprefix("v")


class ResolveMetadata(Protocol):
    """`toolchain_asset_query.resolve_metadata`: the wire metadata for one release."""

    def __call__(
        self,
        *,
        tool: str,
        origin: str | None,
        tool_manifest_url_override: str | None,
        platform: str,
        arch: str,
        extra: str | None,
        version: str,
    ) -> ResolvedMetadata: ...


def resolve_catalogued_metadata(
    *,
    target: str,
    version: str,
    origin: str | None,
    resolve: ResolveMetadata = resolve_metadata,
) -> AssetMetadata:
    query = query_for_target(target)
    return cast(
        AssetMetadata,
        resolve(
            tool="cargo-nextest",
            origin=origin,
            tool_manifest_url_override=None,
            platform=query.platform,
            arch=query.arch,
            extra=query.extra,
            version=canonical_catalogue_version(version),
        ),
    )


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def safe_member(name: str) -> bool:
    normalized = name.replace("\\", "/")
    if normalized.startswith("/") or (
        len(normalized) >= 2 and normalized[1] == _DRIVE_COLON
    ):
        return False
    return ".." not in normalized.split("/")


def extract_verified(archive: Path, destination: Path) -> Path:
    with tempfile.TemporaryDirectory(prefix="soldr-nextest-") as temp:
        root = Path(temp)
        if archive.name.endswith((".tar.gz", ".tgz")):
            with tarfile.open(archive, "r:gz") as handle:
                members = handle.getmembers()
                if any(
                    not safe_member(member.name) or member.issym() or member.islnk()
                    for member in members
                ):
                    raise SystemExit("cargo-nextest archive contains an unsafe path")
                handle.extractall(root)
        elif archive.name.endswith(".zip"):
            with zipfile.ZipFile(archive) as handle:
                if any(not safe_member(name) for name in handle.namelist()):
                    raise SystemExit("cargo-nextest archive contains an unsafe path")
                handle.extractall(root)
        else:
            raise SystemExit(
                f"unsupported cargo-nextest archive format: {archive.name}"
            )

        candidates = [
            path
            for path in root.rglob("cargo-nextest*")
            if path.is_file() and path.name in _NEXTEST_NAMES
        ]
        if len(candidates) != 1:
            raise SystemExit(
                f"expected one cargo-nextest executable, found {len(candidates)}"
            )
        destination.mkdir(parents=True, exist_ok=True)
        output = destination / candidates[0].name
        shutil.copy2(candidates[0], output)
        if not is_windows_host():
            output.chmod(output.stat().st_mode | 0o111)
        return output


def download_verified(metadata: AssetMetadata, destination: Path) -> Path:
    with tempfile.TemporaryDirectory(prefix="soldr-nextest-download-") as temp:
        archive = Path(temp) / str(metadata["filename"])
        materialize_asset(metadata, archive)
        return extract_verified(archive, destination)


class _CliArgs(NamedTuple):
    target: str
    version: str
    output_dir: Path
    origin: str | None


def _parse_cli_args(parser: argparse.ArgumentParser) -> _CliArgs:
    raw = parser.parse_args()
    if (
        not isinstance(raw.target, str)
        or not isinstance(raw.version, str)
        or not isinstance(raw.output_dir, Path)
        or not isinstance(raw.origin, str | None)
    ):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(
        target=raw.target,
        version=raw.version,
        output_dir=raw.output_dir,
        origin=raw.origin,
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", required=True)
    parser.add_argument("--version", required=True)
    parser.add_argument("--output-dir", type=Path, required=True)
    parser.add_argument(
        "--origin",
        default=None,
        help=(
            "soldr-toolchain origin. Default: SOLDR_TOOLCHAIN_ORIGIN, else the "
            "redirect manifest's origins then the built-ins, with failover."
        ),
    )
    args = _parse_cli_args(parser)

    metadata = resolve_catalogued_metadata(
        target=args.target,
        version=args.version,
        origin=args.origin,
    )
    binary = download_verified(metadata, args.output_dir)
    metadata = {
        **metadata,
        "target": args.target,
        "binary": binary.name,
        "verified_sha256": sha256(binary),
    }
    (args.output_dir / "cargo-nextest.json").write_text(
        json.dumps(metadata, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    print(json.dumps(metadata, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
