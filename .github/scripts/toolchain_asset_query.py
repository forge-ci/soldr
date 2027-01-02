#!/usr/bin/env python3
"""Resolve tool asset transport metadata from soldr-toolchain manifests.

The script preserves the friendly call surface the old manifest-branch
query script exposed:

    python3 .github/scripts/toolchain_asset_query.py \
        --platform linux --arch x86 --extra gnu cargo-zigbuild

It reads ``<origin>/manifest.json`` from the first soldr-toolchain origin
that serves it (``--origin`` / ``SOLDR_TOOLCHAIN_ORIGIN``, else the redirect
manifest's origins followed by the built-in list: the forge-ci mirror, then
``https://zackees.github.io/soldr-toolchain``), follows and verifies the
selected tool descriptor, then selects a release/platform entry. With ``--json`` it emits
transport-polymorphic metadata (``urls`` XOR ``parts``) used by deterministic
CI packaging.
Exit status is non-zero when the requested tool/version/platform is absent.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import sys
from dataclasses import asdict, dataclass, replace
from enum import Enum
from pathlib import Path, PurePosixPath, PureWindowsPath
from typing import Any, NamedTuple, Protocol
from urllib.parse import urljoin

sys.path.insert(0, str(Path(__file__).resolve().parent))
# pylint: disable-next=wrong-import-position,wrong-import-order
from _ci_domain import (  # noqa: E402
    TargetArch,
    TargetOs,
    parse_target_arch,
    parse_target_os,
)
from catalogue_http import (
    OriginFetchError,
    display_url,
    is_failover_error,
    toolchain_origins,
    validate_https_url,
    with_origin_failover,
)
from network_client import HttpClient, NetworkFailure, RetryPolicy

HTTP = HttpClient()
FETCH_POLICY = RetryPolicy(attempts=3, budget_secs=95, base_delay_secs=0.5)


class NetworkFetchError(OriginFetchError):
    """A catalogue fetch exhausted retries without receiving bytes."""


OS_ALIASES: dict[str, str] = {
    "linux": "linux",
    "mac": "darwin",
    "macos": "darwin",
    "darwin": "darwin",
    "windows": "windows",
    "win": "windows",
}

ARCH_ALIASES: dict[str, str] = {
    "x86": "x86_64",
    "x64": "x86_64",
    "amd64": "x86_64",
    "x86_64": "x86_64",
    "arm": "aarch64",
    "arm64": "aarch64",
    "aarch64": "aarch64",
    "universal2": "universal2",
}


@dataclass(frozen=True)
class Platform:
    """A catalogue platform selector: `os`/`arch` plus optional `libc`/`abi`.

    Used both for the candidates `platform_candidates` produces and for the
    platform recorded on each catalogue entry. A `None` field is absent.
    """

    os: str | None = None
    arch: str | None = None
    libc: str | None = None
    abi: str | None = None

    @classmethod
    def from_wire(cls, raw: Any) -> Platform:
        """Build from a decoded catalogue platform object."""
        return cls(
            os=raw.get("os"),
            arch=raw.get("arch"),
            libc=raw.get("libc"),
            abi=raw.get("abi"),
        )

    def matches(self, expected: Platform) -> bool:
        """True when this (actual) platform satisfies the `expected` candidate."""
        pairs = (
            (self.os, expected.os),
            (self.arch, expected.arch),
            (self.libc, expected.libc),
            (self.abi, expected.abi),
        )
        for actual, wanted in pairs:
            if wanted is not None:
                if actual != wanted:
                    return False
            elif actual is not None:
                return False
        return True

    def label(self) -> str:
        """`os-arch-libc-abi` with the absent parts left out."""
        return "-".join(
            str(part) for part in (self.os, self.arch, self.libc, self.abi) if part
        )

    def to_dict(self) -> dict:
        """Wire form: only the keys that are present."""
        return {key: value for key, value in asdict(self).items() if value is not None}


@dataclass(frozen=True)
class CataloguePart:
    """One multipart chunk as published, before validation."""

    number: Any
    size_bytes: Any
    sha256: Any
    urls: Any

    @classmethod
    def from_wire(cls, raw: Any) -> CataloguePart:
        """Build from a decoded part object (`raw` must be a dict)."""
        return cls(
            number=raw.get("number"),
            size_bytes=raw.get("size_bytes"),
            sha256=raw.get("sha256", ""),
            urls=raw.get("urls") or [],
        )


@dataclass(frozen=True)
class CatalogueAsset:
    """One asset as published, before validation.

    Fields hold whatever the JSON carried; `normalize_catalogue_asset` is the
    single place that checks them.
    """

    filename: Any
    size_bytes: Any
    sha256: Any
    urls: Any
    parts: Any

    @classmethod
    def from_wire(cls, raw: Any) -> CatalogueAsset:
        """Build from a decoded asset object (`raw` must be a dict).

        `parts` stays the raw decoded value: its shape (list of objects) is
        one of the things `normalize_catalogue_asset` validates.
        """
        return cls(
            filename=raw.get("filename"),
            size_bytes=raw.get("size_bytes"),
            sha256=raw.get("sha256", ""),
            urls=raw.get("urls") or [],
            parts=raw.get("parts") or [],
        )


@dataclass(frozen=True)
class AssetPart:
    """A validated multipart chunk."""

    number: int
    sha256: str
    size_bytes: int
    urls: list[str]


@dataclass(frozen=True)
class Asset:
    """A validated asset: exactly one of `urls` / `parts` is non-empty."""

    platform: Platform
    filename: str
    urls: list[str]
    parts: list[AssetPart]
    sha256: str
    size_bytes: Any

    def to_dict(self) -> dict:
        """Wire form used by the JSON consumers."""
        wire = asdict(self)
        wire["platform"] = self.platform.to_dict()
        return wire


@dataclass(frozen=True)
class PlatformEntry:
    """One `platforms[]` row; either half is `None` when not an object."""

    platform: Platform | None
    asset: CatalogueAsset | None


@dataclass(frozen=True)
class Release:
    """One release; `platforms` is `None` when the manifest had no list."""

    version: Any
    platforms: list[PlatformEntry] | None

    @classmethod
    def from_wire(cls, raw: Any) -> Release:
        """Build from a decoded release object (`raw` must be a dict)."""
        raw_platforms = raw.get("platforms")
        platforms: list[PlatformEntry] | None = None
        if isinstance(raw_platforms, list):
            platforms = []
            for entry in raw_platforms:
                if not isinstance(entry, dict):
                    continue
                platform = entry.get("platform")
                asset = entry.get("asset")
                platforms.append(
                    PlatformEntry(
                        platform=(
                            Platform.from_wire(platform)
                            if isinstance(platform, dict)
                            else None
                        ),
                        asset=(
                            CatalogueAsset.from_wire(asset)
                            if isinstance(asset, dict)
                            else None
                        ),
                    )
                )
        return cls(version=raw.get("version"), platforms=platforms)


@dataclass(frozen=True)
class ToolManifest:
    """A per-tool catalogue manifest: its releases and release channels."""

    releases: list[Release]
    latest_stable: Any
    stable: Any


@dataclass(frozen=True)
class LoadedManifest:
    """A tool manifest together with the URL it was loaded from."""

    url: str
    manifest: ToolManifest


@dataclass(frozen=True)
class ToolMetadata:
    """What `--json` prints: the selected asset plus where it came from."""

    tool: str
    version: Any
    asset: Asset
    manifest_url: str
    schema_version: int = 1

    def to_dict(self) -> dict:
        """Wire form (the JSON schema CI consumers read)."""
        asset = self.asset.to_dict()
        return {
            "schema_version": self.schema_version,
            "tool": self.tool,
            "version": self.version,
            "platform": asset["platform"],
            "filename": asset["filename"],
            "urls": asset["urls"],
            "parts": asset["parts"],
            "sha256": asset["sha256"],
            "size_bytes": asset["size_bytes"],
            "manifest_url": self.manifest_url,
        }


def parse_manifest(payload: Any, url: str) -> ToolManifest:
    """Decode a tool manifest; `url` is only used in the error message."""
    if not isinstance(payload, dict):
        raise SystemExit(f"tool manifest at {url} is not a JSON object")
    raw_releases = payload.get("releases")
    releases = (
        [Release.from_wire(r) for r in raw_releases if isinstance(r, dict)]
        if isinstance(raw_releases, list)
        else []
    )
    raw_channels = payload.get("channels")
    channels = raw_channels if isinstance(raw_channels, dict) else {}
    return ToolManifest(
        releases=releases,
        latest_stable=channels.get("latest-stable"),
        stable=channels.get("stable"),
    )


def fetch_bytes(url: str, *, http: HttpClient = HTTP) -> bytes:
    validate_https_url(url, label="tool manifest")
    try:
        return http.fetch(url, policy=FETCH_POLICY).body
    except NetworkFailure as failure:
        raise NetworkFetchError(
            f"network error fetching the tool manifest: {failure}",
            failover=is_failover_error(failure),
        ) from None


def decode_json(raw: bytes, url: str) -> Any:
    try:
        return json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise SystemExit(f"invalid UTF-8 JSON at {url}: {exc}") from exc


def fetch_json(url: str, *, http: HttpClient = HTTP) -> Any:
    return decode_json(fetch_bytes(url, http=http), url)


class FetchBytes(Protocol):
    """Fetches one HTTPS URL and returns its body; `fetch_bytes` is the real one."""

    def __call__(self, url: str, /) -> bytes: ...


class ToolOrigins(Protocol):
    """`toolchain_origins`: the catalogue origins to try, in order."""

    def __call__(self, explicit: str | None, /) -> list[str]: ...


def load_tool_manifest(
    origin: str, tool: str, *, fetch: FetchBytes = fetch_bytes
) -> LoadedManifest:
    """Follow and verify a tool descriptor from the published root index."""
    root = f"{origin.rstrip('/')}/manifest.json"
    index = decode_json(fetch(root), root)
    if not isinstance(index, dict) or index.get("schema_version") != 1:
        raise SystemExit(f"catalogue index at {root} is not a schema_version 1 object")
    tools = index.get("tools")
    if not isinstance(tools, dict):
        raise SystemExit(f"catalogue index at {root} has no tools object")
    entry = tools.get(tool)
    if not isinstance(entry, dict):
        raise SystemExit(f"catalogue index has no entry for {tool}")
    descriptor = entry.get("descriptor")
    if not isinstance(descriptor, dict):
        raise SystemExit(f"catalogue index has no descriptor for {tool}")
    relative_url = descriptor.get("url")
    if not isinstance(relative_url, str) or not relative_url:
        raise SystemExit(f"catalogue index has no descriptor URL for {tool}")
    expected_sha = str(descriptor.get("sha256", "")).lower()
    if len(expected_sha) != 64 or any(
        character not in "0123456789abcdef" for character in expected_sha
    ):
        raise SystemExit(f"catalogue descriptor for {tool} has no valid sha256")
    expected_size = descriptor.get("size_bytes")
    if (
        not isinstance(expected_size, int)
        or isinstance(expected_size, bool)
        or expected_size <= 0
    ):
        raise SystemExit(f"catalogue descriptor for {tool} has invalid size_bytes")

    url = urljoin(f"{origin.rstrip('/')}/", relative_url)
    raw = fetch(url)
    if len(raw) != expected_size:
        raise SystemExit(
            f"catalogue descriptor size mismatch for {tool}: "
            f"expected {expected_size}, got {len(raw)}"
        )
    actual_sha = hashlib.sha256(raw).hexdigest()
    if actual_sha != expected_sha:
        raise SystemExit(
            f"catalogue descriptor sha256 mismatch for {tool}: "
            f"expected {expected_sha}, got {actual_sha}"
        )
    return LoadedManifest(url, parse_manifest(decode_json(raw, url), url))


class LoadOne(Protocol):
    """`load_tool_manifest` for one origin: the verified manifest, or SystemExit."""

    def __call__(self, origin: str, tool: str, /) -> LoadedManifest: ...


@dataclass(frozen=True)
class ManifestLoader:
    """Collaborators of the origin-failover manifest lookup; tests pass typed fakes."""

    origins: ToolOrigins = toolchain_origins
    load_one: LoadOne = load_tool_manifest


def normalize_os(value: str) -> str:
    os_key = OS_ALIASES.get(value.lower())
    if os_key is None:
        raise SystemExit(
            f"unknown --platform '{value}'. Accepted: {', '.join(sorted(OS_ALIASES))}"
        )
    return os_key


def normalize_arch(value: str) -> str:
    arch_key = ARCH_ALIASES.get(value.lower())
    if arch_key is None:
        raise SystemExit(
            f"unknown --arch '{value}'. Accepted: {', '.join(sorted(ARCH_ALIASES))}"
        )
    return arch_key


class _LinuxLibc(Enum):
    GLIBC = "glibc"
    OTHER = "other"


def parse_linux_libc(raw: str) -> _LinuxLibc:
    return _LinuxLibc.GLIBC if raw in {"gnu", "glibc"} else _LinuxLibc.OTHER


def _is_latest_request(value: str) -> bool:
    return not value or value.lower() == _LATEST_TAG


_LATEST_TAG = "latest"
_COLON_CHAR = ":"


def platform_candidates(
    os_key: str, arch_key: str, extra: str | None
) -> list[Platform]:
    base = Platform(os=os_key, arch=arch_key)
    target_os = parse_target_os(os_key)
    target_arch = parse_target_arch(arch_key)
    if extra:
        normalized = extra.lower()
        if target_os is TargetOs.LINUX:
            if parse_linux_libc(normalized) is _LinuxLibc.GLIBC:
                return [replace(base, libc="glibc"), replace(base, libc="musl")]
            return [replace(base, libc=normalized)]
        return [replace(base, abi=normalized)]

    if target_os is TargetOs.LINUX:
        return [replace(base, libc="glibc"), replace(base, libc="musl"), base]
    if target_os is TargetOs.WINDOWS:
        return [
            replace(base, abi="msvc"),
            replace(base, abi="gnu"),
            replace(base, abi="gnullvm"),
            base,
        ]
    if target_os is TargetOs.DARWIN and target_arch is not TargetArch.UNIVERSAL2:
        return [base, Platform(os="darwin", arch="universal2")]
    return [base]


def version_forms(value: str) -> set[str]:
    if _is_latest_request(value):
        return {value}
    bare = value.removeprefix("v")
    return {value, bare, f"v{bare}"}


def find_release(manifest: ToolManifest, requested: str) -> Release:
    releases = manifest.releases
    if not releases:
        raise SystemExit("tool manifest has no releases")

    selected = requested
    if _is_latest_request(requested):
        selected = (
            manifest.latest_stable or manifest.stable or releases[0].version or ""
        )

    accepted = version_forms(str(selected))
    for release in releases:
        version = str(release.version if release.version is not None else "")
        if version in accepted:
            return release

    known = ", ".join(
        str(r.version if r.version is not None else "?") for r in releases[:8]
    )
    raise SystemExit(
        f"no release '{requested}' in tool manifest. Known versions: {known}"
    )


def platform_matches(actual: Platform, expected: Platform) -> bool:
    return actual.matches(expected)


def find_asset_url(release: Release, candidates: list[Platform]) -> str:
    asset = find_asset(release, candidates, require_sha256=False)
    if not asset.urls:
        raise SystemExit("matched asset is multipart; use --json and a materializer")
    return str(asset.urls[0])


def normalize_catalogue_asset(  # noqa: C901
    platform: Platform, asset: CatalogueAsset, *, require_sha256: bool
) -> Asset:
    urls = asset.urls
    parts = asset.parts
    if bool(urls) == bool(parts):
        raise SystemExit("matched asset must contain exactly one transport shape")
    filename = asset.filename
    if (
        not isinstance(filename, str)
        or not filename
        or filename in {".", ".."}
        or "/" in filename
        or "\\" in filename
        or _COLON_CHAR in filename
        or any(ord(char) < 32 or ord(char) == 127 for char in filename)
        or PurePosixPath(filename).name != filename
        or PureWindowsPath(filename).name != filename
        or PureWindowsPath(filename).drive
        or PureWindowsPath(filename).root
    ):
        raise SystemExit("matched asset has unsafe filename")
    digest = str(asset.sha256).lower()
    if require_sha256 and (
        len(digest) != 64 or any(ch not in "0123456789abcdef" for ch in digest)
    ):
        raise SystemExit("matched asset has no valid sha256")
    normalized_parts: list[AssetPart] = []
    if parts:
        if not isinstance(parts, list):
            raise SystemExit("matched asset has invalid multipart data")
        total_size = 0
        for expected_number, raw_part in enumerate(parts, start=1):
            if not isinstance(raw_part, dict):
                raise SystemExit("matched asset has invalid multipart data")
            part = CataloguePart.from_wire(raw_part)
            part_digest = str(part.sha256).lower()
            part_size = part.size_bytes
            part_urls = part.urls
            if (
                part.number != expected_number
                or not isinstance(part_size, int)
                or isinstance(part_size, bool)
                or part_size <= 0
                or len(part_digest) != 64
                or any(ch not in "0123456789abcdef" for ch in part_digest)
                or not isinstance(part_urls, list)
                or not part_urls
            ):
                raise SystemExit("matched asset has invalid multipart data")
            total_size += part_size
            normalized_part_urls = [
                validate_https_url(
                    url, label=f"matched asset part {expected_number} URL"
                )
                for url in part_urls
            ]
            normalized_parts.append(
                AssetPart(
                    number=expected_number,
                    sha256=part_digest,
                    size_bytes=part_size,
                    urls=normalized_part_urls,
                )
            )
        if total_size != asset.size_bytes:
            raise SystemExit("matched asset multipart size mismatch")
    if urls and not isinstance(urls, list):
        raise SystemExit("matched asset has invalid URLs")
    normalized_urls = [
        validate_https_url(url, label="matched asset URL") for url in urls
    ]
    return Asset(
        platform=platform,
        filename=filename,
        urls=normalized_urls,
        parts=normalized_parts,
        sha256=digest,
        size_bytes=asset.size_bytes,
    )


def normalize_asset(platform: dict, asset: dict, *, require_sha256: bool) -> dict:
    """Wire-dict entry point for callers that hold raw catalogue JSON.

    Typed callers use `normalize_catalogue_asset`; this decodes the two
    objects, delegates, and re-encodes the validated asset.
    """
    return normalize_catalogue_asset(
        Platform.from_wire(platform),
        CatalogueAsset.from_wire(asset),
        require_sha256=require_sha256,
    ).to_dict()


def find_asset(
    release: Release,
    candidates: list[Platform],
    *,
    require_sha256: bool = True,
) -> Asset:
    platforms = release.platforms
    if platforms is None:
        raise SystemExit("release has no platforms list")

    for candidate in candidates:
        for entry in platforms:
            if entry.platform is None or entry.asset is None:
                continue
            if entry.platform.matches(candidate):
                return normalize_catalogue_asset(
                    entry.platform, entry.asset, require_sha256=require_sha256
                )

    wanted = " or ".join(candidate.label() for candidate in candidates)
    available = [
        entry.platform.label() for entry in platforms if entry.platform is not None
    ]
    raise SystemExit(
        f"no platform match for {wanted}; available: {', '.join(sorted(available))}"
    )


def _load_manifest(
    *,
    tool: str,
    origin: str | None,
    tool_manifest_url_override: str | None,
    loader: ManifestLoader | None = None,
) -> LoadedManifest:
    loader = ManifestLoader() if loader is None else loader
    if tool_manifest_url_override:
        url = tool_manifest_url_override
        return LoadedManifest(url, parse_manifest(fetch_json(url), display_url(url)))
    return with_origin_failover(
        loader.origins(origin),
        lambda chosen: loader.load_one(chosen, tool),
        label=f"soldr-toolchain manifest for {tool}",
    )


def resolve_url(
    *,
    tool: str,
    origin: str | None,
    tool_manifest_url_override: str | None,
    platform: str,
    arch: str,
    extra: str | None,
    version: str,
) -> str:
    loaded = _load_manifest(
        tool=tool,
        origin=origin,
        tool_manifest_url_override=tool_manifest_url_override,
    )
    release = find_release(loaded.manifest, version)
    candidates = platform_candidates(
        normalize_os(platform), normalize_arch(arch), extra
    )
    return find_asset_url(release, candidates)


def resolve_tool_metadata(
    *,
    tool: str,
    origin: str | None,
    tool_manifest_url_override: str | None,
    platform: str,
    arch: str,
    extra: str | None,
    version: str,
    loader: ManifestLoader | None = None,
) -> ToolMetadata:
    loader = ManifestLoader() if loader is None else loader
    loaded = _load_manifest(
        tool=tool,
        origin=origin,
        tool_manifest_url_override=tool_manifest_url_override,
        loader=loader,
    )
    release = find_release(loaded.manifest, version)
    os_key = normalize_os(platform)
    arch_key = normalize_arch(arch)
    asset = find_asset(
        release, platform_candidates(os_key, arch_key, extra), require_sha256=True
    )
    return ToolMetadata(
        tool=tool,
        version=release.version,
        asset=asset,
        manifest_url=display_url(loaded.url),
    )


class ResolvedMetadata(dict[str, Any]):
    """Wire-dict metadata returned by `resolve_metadata` (PY-002)."""


def resolve_metadata(
    *,
    tool: str,
    origin: str | None,
    tool_manifest_url_override: str | None,
    platform: str,
    arch: str,
    extra: str | None,
    version: str,
    loader: ManifestLoader | None = None,
) -> ResolvedMetadata:
    """Wire-dict form of `resolve_tool_metadata` for the JSON consumers."""
    loader = ManifestLoader() if loader is None else loader
    return ResolvedMetadata(
        resolve_tool_metadata(
            tool=tool,
            origin=origin,
            tool_manifest_url_override=tool_manifest_url_override,
            platform=platform,
            arch=arch,
            extra=extra,
            version=version,
            loader=loader,
        ).to_dict()
    )


class _CliArgs(NamedTuple):
    tool: str
    origin: str | None
    tool_manifest_url: str | None
    platform: str
    arch: str
    extra: str | None
    version: str
    json: bool


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _CliArgs:
    raw = parser.parse_args(argv)
    if (
        not isinstance(raw.tool, str)
        or not isinstance(raw.origin, str | None)
        or not isinstance(raw.tool_manifest_url, str | None)
        or not isinstance(raw.platform, str)
        or not isinstance(raw.arch, str)
        or not isinstance(raw.extra, str | None)
        or not isinstance(raw.version, str)
        or not isinstance(raw.json, bool)
    ):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(
        tool=raw.tool,
        origin=raw.origin,
        tool_manifest_url=raw.tool_manifest_url,
        platform=raw.platform,
        arch=raw.arch,
        extra=raw.extra,
        version=raw.version,
        json=raw.json,
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tool", help="Tool name under the soldr-toolchain origin.")
    parser.add_argument(
        "--origin",
        default=None,
        help=(
            "Catalogue origin. Default: SOLDR_TOOLCHAIN_ORIGIN, else the "
            "redirect manifest's origins then the built-ins, with failover."
        ),
    )
    parser.add_argument(
        "--tool-manifest-url",
        default=None,
        help="Full per-tool manifest URL override, mainly for tests and mirrors.",
    )
    parser.add_argument(
        "--platform", required=True, help="OS: linux, mac/darwin, windows."
    )
    parser.add_argument(
        "--arch",
        required=True,
        help="Arch: x86/x64/x86_64, arm/arm64/aarch64, universal2.",
    )
    parser.add_argument(
        "--extra", default=None, help="ABI/libc extra: gnu, musl, msvc, gnullvm."
    )
    parser.add_argument(
        "--version", default="latest", help="Release version or latest (default)."
    )
    parser.add_argument(
        "--json", action="store_true", help="emit selected asset metadata as JSON"
    )
    args = _parse_cli_args(parser, argv)

    resolve = resolve_metadata if args.json else resolve_url
    result = resolve(
        tool=args.tool,
        origin=args.origin,
        tool_manifest_url_override=args.tool_manifest_url,
        platform=args.platform,
        arch=args.arch,
        extra=args.extra,
        version=args.version,
    )
    print(json.dumps(result, sort_keys=True) if args.json else result)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
