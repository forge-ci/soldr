#!/usr/bin/env python3
"""Try the soldr-toolchain catalogue first; fall back to source build on a miss.

Replaces ``.github/scripts/fetch_or_build_tool.sh`` (soldr#5719, soldr#5511)
with a typed async Python helper that:
- queries ``toolchain_asset_query`` and downloads/verifies via
  ``download_catalogued_asset`` directly in Python (zero ``python3 -c``),
- extracts archives safely in Python with path-traversal checks (zero raw ``tar``),
- clones and resolves fallback source builds through ``ci._tools.AsyncGitClient``.

Usage:
    python3 .github/scripts/fetch_or_build_tool.py \\
        <tool> <target-triple> <build-tool> <exe-suffix> <dest-dir>
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import asyncio
import io
import re
import shutil
import sys
import tarfile
import tempfile
import zipfile
from collections.abc import Callable
from dataclasses import dataclass
from enum import Enum
from pathlib import Path, PurePosixPath
from typing import NamedTuple, assert_never, cast

_SCRIPTS_DIR = Path(__file__).resolve().parent
_REPO_ROOT = _SCRIPTS_DIR.parents[1]
for _p in (_SCRIPTS_DIR, _REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

import download_catalogued_asset  # noqa: E402  # pylint: disable=wrong-import-position
import toolchain_asset_query  # noqa: E402  # pylint: disable=wrong-import-position
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncArchiveClient,
    AsyncArchiveError,
    AsyncCommandTransport,
    AsyncGitClient,
    AsyncGitOptions,
    AsyncSoldrClient,
    AsyncSoldrError,
    AsyncSoldrOptions,
    CancellationToken,
    OptionalLocks,
    ProbeDeadline,
    RefSpec,
    Revision,
    SoldrBuildRequest,
    StdioMode,
    parse_soldr_build_options,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

_DRIVE_COLON = ":"
_ZSTD_MAX_TAR_BYTES = 256 * 1024 * 1024
_BUILD_DEADLINE_SECS = 1800.0


class ManagedTool(Enum):
    CRGX = "crgx"
    CARGO_CHEF = "cargo-chef"


class BuildBackend(Enum):
    SOLDR_BUILD = "soldr-build"


@dataclass(frozen=True)
class ToolSpec:
    tool: ManagedTool
    version_source: Path
    version_pattern: str
    upstream_repo: str
    commit_env_var: str
    cargo_extra_args: tuple[str, ...]


@dataclass(frozen=True)
class CatalogueTarget:
    platform: str
    arch: str
    extra: str | None


@dataclass(frozen=True)
class FetchResult:
    binary_path: Path
    source_commit: str
    used_catalogue: bool


# stringly: edge
def parse_managed_tool(raw: str) -> ManagedTool:
    for member in ManagedTool:
        if member.value == raw:
            return member
    raise SystemExit(f"fetch_or_build_tool.py: unknown tool {raw!r}")


# stringly: edge
def parse_build_backend(raw: str) -> BuildBackend:
    for member in BuildBackend:
        if member.value == raw:
            return member
    raise SystemExit(f"fetch_or_build_tool.py: unknown build-tool {raw!r}")


# stringly: edge
def _tool_wire(tool: ManagedTool) -> str:
    return tool.value


def tool_spec(tool: ManagedTool) -> ToolSpec:
    match tool:
        case ManagedTool.CRGX:
            return ToolSpec(
                tool=tool,
                version_source=Path("crates/soldr-fetch/src/fetch/mod.rs"),
                version_pattern=r'MANAGED_CRGX_VERSION:\s*&str\s*=\s*"([^"]+)"',
                upstream_repo="https://github.com/yfedoseev/crgx.git",
                commit_env_var="CRGX_SOURCE_COMMIT",
                cargo_extra_args=(),
            )
        case ManagedTool.CARGO_CHEF:
            return ToolSpec(
                tool=tool,
                version_source=Path("crates/soldr-fetch/src/fetch/known_tools.rs"),
                version_pattern=r'CARGO_CHEF_PINNED_VERSION:\s*&str\s*=\s*"([^"]+)"',
                upstream_repo="https://github.com/LukeMathWalker/cargo-chef.git",
                commit_env_var="CARGO_CHEF_SOURCE_COMMIT",
                cargo_extra_args=("--bin", "cargo-chef"),
            )
        case _:
            assert_never(tool)


_TARGET_TABLE: dict[str, CatalogueTarget] = {
    "x86_64-pc-windows-msvc": CatalogueTarget("windows", "x86", "msvc"),
    "aarch64-pc-windows-msvc": CatalogueTarget("windows", "arm", "msvc"),
    "x86_64-unknown-linux-gnu": CatalogueTarget("linux", "x86", "gnu"),
    "aarch64-unknown-linux-gnu": CatalogueTarget("linux", "arm", "gnu"),
    "x86_64-unknown-linux-musl": CatalogueTarget("linux", "x86", "musl"),
    "aarch64-unknown-linux-musl": CatalogueTarget("linux", "arm", "musl"),
    "x86_64-apple-darwin": CatalogueTarget("mac", "x86", None),
    "aarch64-apple-darwin": CatalogueTarget("mac", "arm", None),
}


def resolve_catalogue_target(target: str) -> CatalogueTarget:
    entry = _TARGET_TABLE.get(target)
    if entry is None:
        raise SystemExit(
            f"fetch_or_build_tool.py: no catalogue mapping for target {target}"
        )
    return entry


def resolve_pinned_version(repo_root: Path, spec: ToolSpec) -> str:
    source_path = repo_root / spec.version_source
    text = source_path.read_text(encoding="utf-8")
    match = re.search(spec.version_pattern, text)
    if match is None or not match.group(1).strip():
        raise SystemExit(
            f"fetch_or_build_tool.py: failed to resolve version for {_tool_wire(spec.tool)}"
        )
    return match.group(1).strip()


def safe_archive_member(name: str) -> bool:
    normalized = name.replace("\\", "/")
    if normalized.startswith("/") or (
        len(normalized) >= 2 and normalized[1] == _DRIVE_COLON
    ):
        return False
    return ".." not in PurePosixPath(normalized).parts


def _extract_from_tarfile(handle: tarfile.TarFile, expected_name: str) -> bytes | None:
    members = handle.getmembers()
    if any(
        not safe_archive_member(member.name) or member.issym() or member.islnk()
        for member in members
    ):
        raise ValueError("archive contains an unsafe path or link")
    for member in members:
        if member.isfile() and PurePosixPath(member.name).name == expected_name:
            stream = handle.extractfile(member)
            if stream is not None:
                return stream.read()
    return None


async def extract_binary_from_archive(
    archive: Path,
    *,
    expected_name: str,
    cancellation: CancellationToken | None = None,
) -> bytes | None:
    """Safely extract ``expected_name`` from a `.tar.zst`, `.tar.gz`, `.tar.xz`, or `.zip`."""
    lower = archive.name.lower()
    if lower.endswith(".zip"):
        with zipfile.ZipFile(archive) as zhandle:
            infos = zhandle.infolist()
            if any(not safe_archive_member(info.filename) for info in infos):
                raise ValueError(f"{archive.name}: unsafe zip path")
            for info in infos:
                if (
                    not info.is_dir()
                    and PurePosixPath(info.filename.replace("\\", "/")).name
                    == expected_name
                ):
                    return zhandle.read(info)
        return None

    if lower.endswith((".tar.zst", ".tar.zstd")):
        try:
            tar_bytes = await AsyncArchiveClient().decompress_zstd_bytes(
                archive,
                max_bytes=_ZSTD_MAX_TAR_BYTES,
                deadline_secs=120.0,
                cancellation=cancellation,
            )
        except AsyncArchiveError as exc:
            raise RuntimeError(
                f"zstd decompression failed for {archive.name}: {exc.detail}"
            ) from exc
        with tarfile.open(fileobj=io.BytesIO(tar_bytes), mode="r:") as thandle:
            return _extract_from_tarfile(thandle, expected_name)

    with tarfile.open(archive, mode="r:*") as thandle:
        return _extract_from_tarfile(thandle, expected_name)


def _record_github_env(env_var: str, value: str, github_env: Path | None) -> None:
    if github_env is None:
        return
    github_env.parent.mkdir(parents=True, exist_ok=True)
    with github_env.open("a", encoding="utf-8") as handle:
        handle.write(f"{env_var}={value}\n")


class _CatalogueMetadata(dict[str, object]):
    """Boundary JSON mapping returned by ``toolchain_asset_query``."""


def _try_catalogue_download(
    tool: ManagedTool, version: str, target_info: CatalogueTarget, work_tmp: Path
) -> Path | None:
    name = _tool_wire(tool)
    resolver = cast(
        Callable[..., _CatalogueMetadata],
        toolchain_asset_query.resolve_metadata,
    )
    downloader = cast(
        Callable[[_CatalogueMetadata, Path], object],
        download_catalogued_asset.download_verified,
    )
    try:
        metadata = resolver(
            tool=name,
            origin=None,
            tool_manifest_url_override=None,
            platform=target_info.platform,
            arch=target_info.arch,
            extra=target_info.extra,
            version=version,
        )
    except SystemExit:
        return None
    filename = str(metadata["filename"])
    dest = work_tmp / filename
    downloader(metadata, dest)
    return dest


async def fetch_or_build(
    *,
    repo_root: Path,
    tool: ManagedTool,
    target: str,
    build_tool: BuildBackend,
    exe_suffix: str,
    dest_dir: Path,
    github_env: Path | None = None,
    runner_temp: Path | None = None,
    cancellation: CancellationToken | None = None,
    git_transport: AsyncCommandTransport | None = None,
) -> FetchResult:
    """Fetch verified prebuilt ``tool`` from the catalogue, or source-build via soldr."""
    spec = tool_spec(tool)
    target_info = resolve_catalogue_target(target)
    version = resolve_pinned_version(repo_root, spec)
    name = _tool_wire(tool)
    expected_bin = f"{name}{exe_suffix}"
    dest_dir.mkdir(parents=True, exist_ok=True)
    output_path = dest_dir / expected_bin

    with tempfile.TemporaryDirectory(prefix=f"soldr-fetch-{name}-") as tmp_raw:
        asset_path = _try_catalogue_download(tool, version, target_info, Path(tmp_raw))
        if asset_path is not None and asset_path.is_file():
            print(f"catalogue hit: {name} {version} {target} (sha256 verified)")
            payload = await extract_binary_from_archive(
                asset_path, expected_name=expected_bin, cancellation=cancellation
            )
            if payload is not None:
                output_path.write_bytes(payload)
                output_path.chmod(0o755)
                _record_github_env(spec.commit_env_var, "prebuilt", github_env)
                print(f"fetched prebuilt {name} {version} for {target} into {dest_dir}")
                return FetchResult(
                    binary_path=output_path,
                    source_commit="prebuilt",
                    used_catalogue=True,
                )
            print(
                f"extracted archive missing {expected_bin}; falling back to source build",
                file=sys.stderr,
            )

    print(f"catalogue miss for {name} {version} {target}; source-building")
    base_temp = runner_temp or Path(tempfile.gettempdir())
    work_dir = base_temp / f"{name}-build"
    if work_dir.exists():
        shutil.rmtree(work_dir)
    work_dir.parent.mkdir(parents=True, exist_ok=True)

    clone_client = AsyncGitClient(
        work_dir.parent,
        AsyncGitOptions(
            locks=OptionalLocks.GIT_DEFAULT,
            deadline=ProbeDeadline.BATCH,
            cancellation=cancellation,
        ),
        transport=git_transport,
    )
    await clone_client.clone(
        spec.upstream_repo,
        work_dir,
        branch=RefSpec(f"v{version}"),
        depth=1,
    )
    repo_client = AsyncGitClient(
        work_dir,
        AsyncGitOptions(
            locks=OptionalLocks.DISABLED,
            deadline=ProbeDeadline.FAST,
            cancellation=cancellation,
        ),
        transport=git_transport,
    )
    commit_sha = (await repo_client.resolve_commit(Revision("HEAD"))).value
    _record_github_env(spec.commit_env_var, commit_sha, github_env)

    manifest_path = work_dir / "Cargo.toml"
    print(f"=== building {name} v{version} (release) for {target} via soldr build ===")
    match build_tool:
        case BuildBackend.SOLDR_BUILD:
            build_req = SoldrBuildRequest(
                release=True,
                manifest_path=manifest_path,
                target=target,
                extra_options=parse_soldr_build_options(spec.cargo_extra_args),
                deadline_secs=_BUILD_DEADLINE_SECS,
            )
        case _:
            assert_never(build_tool)

    soldr_client = AsyncSoldrClient(
        AsyncSoldrOptions(cwd=repo_root, cancellation=cancellation)
    )
    try:
        await soldr_client.build(
            build_req,
            cwd=repo_root,
            stdio_mode=StdioMode.CAPTURE,
            check=True,
        )
    except AsyncSoldrError as exc:
        raise SystemExit(
            f"fetch_or_build_tool.py: source build failed for {name}: {exc}"
        ) from exc

    built = work_dir / "target" / target / "release" / expected_bin
    if not built.is_file():
        raise SystemExit(f"source build completed but binary missing at {built}")
    shutil.copy2(built, output_path)
    output_path.chmod(0o755)
    print(f"source-built {name} {version} for {target} into {dest_dir}")
    return FetchResult(
        binary_path=output_path,
        source_commit=commit_sha,
        used_catalogue=False,
    )


class _CliArgs(NamedTuple):
    tool: str
    target: str
    build_tool: str
    exe_suffix: str
    dest_dir: Path


def parse_cli_args(parser: argparse.ArgumentParser, argv: list[str] | None) -> _CliArgs:
    raw = parser.parse_args(argv)
    return _CliArgs(
        tool=raw.tool,
        target=raw.target,
        build_tool=raw.build_tool,
        exe_suffix=raw.exe_suffix,
        dest_dir=raw.dest_dir,
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tool", help="Managed tool name: crgx | cargo-chef")
    parser.add_argument("target", help="Target triple, e.g. x86_64-unknown-linux-gnu")
    parser.add_argument("build_tool", help="Fallback build backend (soldr-build)")
    parser.add_argument("exe_suffix", help="Executable suffix (.exe or empty string)")
    parser.add_argument("dest_dir", type=Path, help="Destination directory for binary")
    args = parse_cli_args(parser, argv)

    github_env_raw = _env.get(EnvKey.GITHUB_ENV, "")
    runner_temp_raw = _env.get(EnvKey.RUNNER_TEMP, "")
    asyncio.run(
        fetch_or_build(
            repo_root=_REPO_ROOT,
            tool=parse_managed_tool(args.tool),
            target=args.target,
            build_tool=parse_build_backend(args.build_tool),
            exe_suffix=args.exe_suffix,
            dest_dir=args.dest_dir,
            github_env=Path(github_env_raw) if github_env_raw else None,
            runner_temp=Path(runner_temp_raw) if runner_temp_raw else None,
        )
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
