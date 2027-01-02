#!/usr/bin/env python3
"""Fetch the release's crgx and cargo-chef support binaries (soldr#2469).

The release archive contains more than the soldr executable.  `crgx` and
`cargo-chef` are resolved from the soldr-toolchain catalogue for each release
target, checked against the catalogue's SHA-256, and staged beside soldr before
`release_manifest.py` records their provenance.

This was inline Python in `auto-release.yml`, where neither target mapping nor
catalogue integrity behavior was unit-testable.  Keep release workflow YAML to
orchestration: this script owns the fetch, verification, extraction, and
staging logic.

Usage (CI):
    python3 .github/scripts/fetch_release_support_binaries.py \
        --target x86_64-unknown-linux-gnu \
        --driver target/release/soldr \
        --issue-url https://github.com/zackees/soldr-toolchain/issues/47
"""

# pyright: strict

from __future__ import annotations

import argparse
import asyncio
import hashlib
import json
import re
import shutil
import stat
import sys
import tarfile
import tempfile
import zipfile
from dataclasses import dataclass
from pathlib import Path, PureWindowsPath
from typing import Any, Callable, Mapping, NamedTuple, Protocol, cast
from urllib.parse import urljoin

_BOOT_ROOT = Path(__file__).resolve().parents[2]
for _p in (Path(__file__).resolve().parent, _BOOT_ROOT / "src", _BOOT_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncSoldrClient,
    AsyncSoldrError,
    AsyncSoldrOptions,
    StdioMode,
)
from _tools.targets import (  # noqa: E402  # pylint: disable=wrong-import-position
    TargetTriple,
    try_parse_target_triple,
)
from catalogue_http import (  # noqa: E402  # pylint: disable=wrong-import-position
    display_url,
    toolchain_origins,
    with_origin_failover,
)
from network_client import (  # noqa: E402  # pylint: disable=wrong-import-position
    HttpClient,
    NetworkFailure,
    RetryPolicy,
)
from release_artifacts import (  # noqa: E402  # pylint: disable=wrong-import-position
    binary_suffix,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position


class JsonDict(dict[str, Any]):
    """Typed JSON object boundary (PY-002)."""


class PlatformWire(dict[str, str]):
    """Wire platform selector object (PY-002)."""


@dataclass(frozen=True)
class PinnedConstant:
    """A Rust string constant: the file holding it and its name."""

    relative: str
    constant: str


@dataclass(frozen=True)
class ToolchainPlatform:
    """A soldr-toolchain platform selector; `libc`/`abi` are absent when `None`."""

    os: str
    arch: str
    libc: str | None = None
    abi: str | None = None

    def to_dict(self) -> PlatformWire:
        """The catalogue's JSON platform object (absent keys omitted)."""
        wire = PlatformWire({"os": self.os, "arch": self.arch})
        if self.libc is not None:
            wire["libc"] = self.libc
        if self.abi is not None:
            wire["abi"] = self.abi
        return wire


@dataclass(frozen=True)
class ToolCatalog:
    """A verified per-tool catalogue: its URL and the decoded JSON document."""

    url: str
    document: JsonDict


REPO_ROOT = Path(__file__).resolve().parents[2]
DEFAULT_ISSUE_URL = "https://github.com/zackees/soldr-toolchain/issues/47"
CRGX_VERSION = PinnedConstant(
    "crates/soldr-fetch/src/fetch/mod.rs", "MANAGED_CRGX_VERSION"
)
CARGO_CHEF_VERSION = PinnedConstant(
    "crates/soldr-fetch/src/fetch/known_tools.rs",
    "CARGO_CHEF_PINNED_VERSION",
)
MAX_PART_BYTES = 95 * 1024 * 1024
# One publication is the root index plus the per-tool catalogues, over every
# origin together. One archive (or archive part) covers all of its mirrors.
PUBLICATION_BUDGET_SECS = 240.0
ARCHIVE_POLICY = RetryPolicy(timeout_secs=60.0, budget_secs=600.0)


class SupportBinaryError(RuntimeError):
    """A catalogue, archive, or staging defect that must stop the release."""


_PLATFORM_TABLE: dict[TargetTriple, ToolchainPlatform] = {
    TargetTriple.X86_64_UNKNOWN_LINUX_GNU: ToolchainPlatform(
        "linux", "x86_64", libc="glibc"
    ),
    TargetTriple.AARCH64_UNKNOWN_LINUX_GNU: ToolchainPlatform(
        "linux", "aarch64", libc="glibc"
    ),
    TargetTriple.X86_64_UNKNOWN_LINUX_MUSL: ToolchainPlatform(
        "linux", "x86_64", libc="musl"
    ),
    TargetTriple.AARCH64_UNKNOWN_LINUX_MUSL: ToolchainPlatform(
        "linux", "aarch64", libc="musl"
    ),
    TargetTriple.X86_64_APPLE_DARWIN: ToolchainPlatform("darwin", "x86_64"),
    TargetTriple.AARCH64_APPLE_DARWIN: ToolchainPlatform("darwin", "aarch64"),
    TargetTriple.X86_64_PC_WINDOWS_MSVC: ToolchainPlatform(
        "windows", "x86_64", abi="msvc"
    ),
    TargetTriple.AARCH64_PC_WINDOWS_MSVC: ToolchainPlatform(
        "windows", "aarch64", abi="msvc"
    ),
}


def platform_for_target(target: str) -> ToolchainPlatform:
    """Translate Soldr's target triple to a soldr-toolchain platform object."""
    parsed = try_parse_target_triple(target)
    if parsed is None:
        raise SupportBinaryError(f"no soldr-toolchain platform mapping for {target}")
    try:
        return _PLATFORM_TABLE[parsed]
    except KeyError as error:
        raise SupportBinaryError(
            f"no soldr-toolchain platform mapping for {target}"
        ) from error


def read_pinned_version(root: Path, spec: PinnedConstant) -> str:
    """Read a Rust string constant without maintaining a second version pin."""
    relative, constant = spec.relative, spec.constant
    text = (root / relative).read_text(encoding="utf-8")
    match = re.search(rf'{constant}\s*:\s*&str\s*=\s*"([^"]+)"', text)
    if not match:
        raise SupportBinaryError(f"could not read {constant} from {relative}")
    return match.group(1)


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def is_sha256(value: str) -> bool:
    return len(value) == 64 and all(
        character in "0123456789abcdef" for character in value
    )


def download_verified(
    client: HttpClient, urls: list[object], expected_sha: str, destination: Path
) -> str:
    """Download the first reachable mirror; a wrong digest stops the release."""
    if not is_sha256(expected_sha):
        raise SupportBinaryError("catalogued asset has no valid sha256")
    if not urls:
        raise SupportBinaryError("catalogued asset has no URLs")
    try:
        response = client.fetch_first([str(url) for url in urls], policy=ARCHIVE_POLICY)
    except NetworkFailure as error:
        raise SupportBinaryError(f"all catalogue URLs failed: {error}") from None
    destination.write_bytes(response.body)
    actual_sha = sha256_file(destination)
    if actual_sha != expected_sha:
        raise SupportBinaryError(
            f"catalogued asset sha256 mismatch from {display_url(response.url)}: "
            f"expected {expected_sha}, got {actual_sha}"
        )
    return response.url


def download_catalogued_asset(  # noqa: C901
    client: HttpClient, asset: JsonDict, destination: Path
) -> str:
    """Download a direct asset or reconstruct a catalogue-v2 multipart asset."""
    expected_sha = str(asset.get("sha256", "")).lower()
    if not is_sha256(expected_sha):
        raise SupportBinaryError("catalogued asset has no valid sha256")
    declared_size = asset.get("size_bytes")
    if (
        not isinstance(declared_size, int)
        or isinstance(declared_size, bool)
        or declared_size <= 0
    ):
        raise SupportBinaryError(
            f"catalogued asset has invalid size_bytes {declared_size!r}"
        )

    urls: list[object] = cast(list[object], asset.get("urls") or [])
    parts: list[JsonDict] = cast(list[JsonDict], asset.get("parts") or [])
    if urls and parts:
        raise SupportBinaryError(
            "catalogued asset mixes direct URLs and multipart data"
        )
    if urls:
        source = download_verified(client, urls, expected_sha, destination)
    elif parts:
        sources: list[str] = []
        with destination.open("wb") as output:
            for expected_number, part in enumerate(parts, start=1):
                number: object = part.get("number")
                if (
                    not isinstance(number, int)
                    or isinstance(number, bool)
                    or number != expected_number
                ):
                    raise SupportBinaryError(
                        "catalogued multipart asset has non-contiguous parts"
                    )
                size: object = part.get("size_bytes")
                if (
                    not isinstance(size, int)
                    or isinstance(size, bool)
                    or not 1 <= size <= MAX_PART_BYTES
                ):
                    raise SupportBinaryError(
                        f"catalogued part {expected_number} has invalid size_bytes {size!r}"
                    )
                part_path = destination.with_name(
                    f"{destination.name}.part-{expected_number:04d}"
                )
                part_urls: list[object] = cast(list[object], part.get("urls") or [])
                source = download_verified(
                    client,
                    part_urls,
                    str(part.get("sha256", "")).lower(),
                    part_path,
                )
                if part_path.stat().st_size != size:
                    raise SupportBinaryError(
                        f"catalogued part {expected_number} size mismatch: "
                        f"expected {size}, got {part_path.stat().st_size}"
                    )
                with part_path.open("rb") as part_input:
                    shutil.copyfileobj(part_input, output)
                part_path.unlink()
                sources.append(source)
        source = f"{sources[0]} ({len(sources)} multipart chunk(s))"
    else:
        raise SupportBinaryError(
            "catalogued asset has neither direct URLs nor multipart data"
        )

    if destination.stat().st_size != declared_size:
        raise SupportBinaryError(
            f"catalogued asset size mismatch: expected {declared_size}, "
            f"got {destination.stat().st_size}"
        )
    actual_sha = sha256_file(destination)
    if actual_sha != expected_sha:
        raise SupportBinaryError(
            f"reconstructed asset sha256 mismatch: expected {expected_sha}, got {actual_sha}"
        )
    return source


@dataclass(frozen=True)
class PublicationFetch:
    """Reads one origin's publication under a deadline shared by its files."""

    client: HttpClient
    origin: str
    deadline: float

    def read(self, url: str) -> bytes:
        return self.client.fetch(url, deadline=self.deadline).body


def load_tool_catalog(
    fetch: PublicationFetch, index: JsonDict, tool: str, issue_url: str
) -> ToolCatalog:
    """Load a per-tool catalogue after verifying its index-recorded digest."""
    origin = fetch.origin
    index_url = f"{origin}/manifest.json"
    tools_map: JsonDict = cast(JsonDict, index.get("tools") or {})
    entry: JsonDict = cast(JsonDict, tools_map.get(tool) or {})
    descriptor: JsonDict = cast(JsonDict, entry.get("descriptor") or {})
    descriptor_url: object = descriptor.get("url")
    if not isinstance(descriptor_url, str) or not descriptor_url:
        raise SupportBinaryError(
            f"{display_url(index_url)} has no descriptor URL for {tool}; "
            f"support coverage is tracked in {issue_url}"
        )
    catalog_url = urljoin(f"{origin}/", descriptor_url)
    expected_sha = str(descriptor.get("sha256") or "").lower()
    if not is_sha256(expected_sha):
        raise SupportBinaryError(
            f"{display_url(index_url)} descriptor for {tool} lacks a valid sha256"
        )
    raw = fetch.read(catalog_url)
    if sha256_bytes(raw) != expected_sha:
        raise SupportBinaryError(
            f"{display_url(catalog_url)} sha256 mismatch against "
            f"{display_url(index_url)} descriptor"
        )
    try:
        return ToolCatalog(catalog_url, json.loads(raw.decode("utf-8")))
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        raise SupportBinaryError(
            f"invalid tool catalogue at {display_url(catalog_url)}: {error}"
        ) from error


def validate_archive_member(name: str) -> None:
    """Reject archive paths that could escape the temporary extraction root."""
    normalized = name.replace("\\", "/")
    posix_path = Path(normalized)
    windows_path = PureWindowsPath(name)
    if (
        not name
        or posix_path.is_absolute()
        or windows_path.is_absolute()
        or windows_path.drive
        or ".." in posix_path.parts
    ):
        raise SupportBinaryError(f"unsafe path in support archive: {name!r}")


def validate_zip_members(contents: zipfile.ZipFile) -> None:
    for member in contents.infolist():
        validate_archive_member(member.filename)
        if stat.S_ISLNK(member.external_attr >> 16):
            raise SupportBinaryError(
                f"symlink in support archive is not allowed: {member.filename!r}"
            )


def validate_tar_members(contents: tarfile.TarFile) -> None:
    for member in contents.getmembers():
        validate_archive_member(member.name)
        if member.issym() or member.islnk():
            raise SupportBinaryError(
                f"link in support archive is not allowed: {member.name!r}"
            )
        if not (member.isfile() or member.isdir()):
            raise SupportBinaryError(
                f"special entry in support archive is not allowed: {member.name!r}"
            )


def extract_archive(
    archive: Path, extract_dir: Path, target: str, driver: Path
) -> None:
    """Extract a verified support archive through the matching supported route."""
    name = archive.name
    if name.endswith(".tar.zst"):
        driver_candidates = [
            driver,
            Path(f"{driver}.exe"),
            Path(f"target/{target}/release/soldr{binary_suffix(target)}"),
            Path(f"target/release/soldr{binary_suffix(target)}"),
        ]
        actual_driver = next(
            (path for path in driver_candidates if path.is_file()), None
        )
        if actual_driver is None:
            raise SupportBinaryError(
                f"no soldr driver found; tried {driver_candidates}"
            )
        asyncio.run(
            AsyncSoldrClient(
                AsyncSoldrOptions(program=str(actual_driver))
            ).archive_extract(
                archive,
                extract_dir,
                stdio_mode=StdioMode.INHERIT,
                check=True,
            )
        )
    elif name.endswith(".zip"):
        with zipfile.ZipFile(archive) as contents:
            validate_zip_members(contents)
            contents.extractall(extract_dir)
    elif name.endswith(".tar.gz") or name.endswith(".tgz"):
        with tarfile.open(archive, "r:gz") as contents:
            validate_tar_members(contents)
            contents.extractall(extract_dir)
    else:
        raise SupportBinaryError(f"unsupported support archive format: {archive}")


# stringly: edge
def _source_commit_var(tool: str) -> str:
    return "CRGX_SOURCE_COMMIT" if tool == "crgx" else "CARGO_CHEF_SOURCE_COMMIT"


# stringly: edge
def _bin_dir_sort_rank(path: Path) -> int:
    return 0 if path.parent.name == "bin" else 1


def write_source_commit(github_env: Path, tool: str, release_version: str) -> None:
    variable = _source_commit_var(tool)
    with github_env.open("a", encoding="utf-8") as handle:
        handle.write(f"{variable}=soldr-toolchain:{release_version}\n")


class ExtractArchive(Protocol):
    """`extract_archive`: unpack one verified support archive into `extract_dir`."""

    def __call__(
        self, archive: Path, extract_dir: Path, target: str, driver: Path, /
    ) -> None: ...


def fetch_tool(
    *,
    client: HttpClient,
    loaded: ToolCatalog,
    target: str,
    tool: str,
    version: str,
    output_dir: Path,
    driver: Path,
    issue_url: str,
    github_env: Path,
    extract: ExtractArchive = extract_archive,
) -> None:
    """Download, verify, extract, and stage one tool for the requested target."""
    release_version = version if version.startswith("v") else f"v{version}"
    catalog_url, catalog = loaded.url, loaded.document
    release = next(
        (
            entry
            for entry in catalog.get("releases", [])
            if entry.get("version") == release_version
        ),
        None,
    )
    if release is None:
        raise SupportBinaryError(
            f"{display_url(catalog_url)} has no release {release_version}; "
            f"support coverage is tracked in {issue_url}"
        )
    platform = platform_for_target(target)
    platform_entry = next(
        (
            entry
            for entry in release.get("platforms", [])
            if entry.get("platform") == platform.to_dict()
        ),
        None,
    )
    if platform_entry is None:
        raise SupportBinaryError(
            f"{display_url(catalog_url)} release {release_version} has no asset "
            f"for {target} ({platform.to_dict()}); "
            f"support coverage is tracked in {issue_url}"
        )
    asset = platform_entry["asset"]
    with tempfile.TemporaryDirectory(prefix=f"{tool}-support-") as temp_dir:
        temporary = Path(temp_dir)
        archive = temporary / asset["filename"]
        source_url = download_catalogued_asset(client, asset, archive)
        print(
            f"fetched {tool} {release_version} for {target}: {display_url(source_url)}"
        )
        extract_dir = temporary / "extract"
        extract_dir.mkdir()
        extract(archive, extract_dir, target, driver)
        binary_name = f"{tool}{binary_suffix(target)}"
        matches = [path for path in extract_dir.rglob(binary_name) if path.is_file()]
        if not matches:
            raise SupportBinaryError(
                f"{tool} support archive did not contain {binary_name}"
            )
        matches.sort(
            key=lambda path: (
                _bin_dir_sort_rank(path),
                len(path.parts),
                str(path),
            )
        )
        destination = output_dir / binary_name
        shutil.copy2(matches[0], destination)
        destination.chmod(destination.stat().st_mode | 0o755)
        write_source_commit(github_env, tool, release_version)
        print(f"staged {destination} from {matches[0]}")


def parse_index(raw: bytes, index_url: str) -> JsonDict:
    """Decode the root index, which must be a JSON object."""
    try:
        decoded: object = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        raise SupportBinaryError(
            f"invalid toolchain index at {display_url(index_url)}: {error}"
        ) from error
    if not isinstance(decoded, dict):
        raise SupportBinaryError(
            f"toolchain index at {display_url(index_url)} is not a JSON object"
        )
    return JsonDict(cast(dict[str, Any], decoded))


def load_publication(
    fetch: PublicationFetch, tools: tuple[str, ...], issue_url: str
) -> Mapping[str, ToolCatalog]:
    """Fetch the root index and every tool's catalogue from one origin."""
    index_url = f"{fetch.origin}/manifest.json"
    index = parse_index(fetch.read(index_url), index_url)
    return {tool: load_tool_catalog(fetch, index, tool, issue_url) for tool in tools}


class CliArgs(NamedTuple):
    target: str
    driver: Path
    package_dir: Path
    origin: str | None
    issue_url: str
    repo_root: Path
    github_env: Path


def parse_cli(parser: argparse.ArgumentParser, argv: list[str] | None) -> CliArgs:
    raw = parser.parse_args(argv)
    if raw.github_env is None:
        parser.error("--github-env is required outside GitHub Actions")
    return CliArgs(
        target=raw.target,
        driver=raw.driver,
        package_dir=raw.package_dir,
        origin=raw.origin,
        issue_url=raw.issue_url,
        repo_root=raw.repo_root,
        github_env=raw.github_env,
    )


def stage_support_binaries(
    args: CliArgs,
    client: HttpClient,
    find_origins: Callable[[str | None], list[str]] = toolchain_origins,
) -> None:
    output_dir: Path = args.package_dir
    output_dir.mkdir(parents=True, exist_ok=True)
    versions = {
        "crgx": read_pinned_version(args.repo_root, CRGX_VERSION),
        "cargo-chef": read_pinned_version(args.repo_root, CARGO_CHEF_VERSION),
    }
    origins = find_origins(args.origin)
    origin_budget_secs = PUBLICATION_BUDGET_SECS / len(origins)

    def load(origin: str) -> Mapping[str, ToolCatalog]:
        deadline = client.monotonic() + origin_budget_secs
        fetch = PublicationFetch(client, origin.rstrip("/"), deadline)
        return load_publication(fetch, tuple(versions), args.issue_url)

    # The index and every catalogue fail over together, before anything is
    # staged: a run never pairs one origin's index with another's catalogue.
    catalogs = with_origin_failover(origins, load, label="soldr-toolchain publication")
    for tool, version in versions.items():
        fetch_tool(
            client=client,
            loaded=catalogs[tool],
            target=args.target,
            tool=tool,
            version=version,
            output_dir=output_dir,
            driver=args.driver,
            issue_url=args.issue_url,
            github_env=args.github_env,
        )


def main(
    argv: list[str] | None = None,
    client: HttpClient | None = None,
    find_origins: Callable[[str | None], list[str]] = toolchain_origins,
) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", required=True)
    parser.add_argument("--driver", type=Path, required=True)
    parser.add_argument("--package-dir", type=Path, default=Path("dist/package"))
    parser.add_argument(
        "--origin",
        default=None,
        help=(
            "soldr-toolchain origin. Default: SOLDR_TOOLCHAIN_ORIGIN, else the "
            "redirect manifest's origins then the built-ins, with failover."
        ),
    )
    parser.add_argument("--issue-url", default=DEFAULT_ISSUE_URL)
    parser.add_argument("--repo-root", type=Path, default=REPO_ROOT)
    parser.add_argument("--github-env", type=Path, default=_env.get(EnvKey.GITHUB_ENV))
    args = parse_cli(parser, argv)
    try:
        stage_support_binaries(args, client or HttpClient(), find_origins)
    except (OSError, AsyncSoldrError, SupportBinaryError) as error:
        print(str(error), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
