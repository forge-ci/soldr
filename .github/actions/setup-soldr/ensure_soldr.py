#!/usr/bin/env python3
from __future__ import annotations

import json
import os
import platform
import shutil
import stat
import subprocess
import sys
import tempfile
import urllib.error
import urllib.request
from dataclasses import dataclass
from enum import Enum
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "src"))
from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

# The sibling module lives beside this file, which is executed as a script by
# the action rather than imported as a package -- so sys.path must be extended
# before the import, and the import genuinely cannot move to the top.
# pylint: disable-next=wrong-import-position
sys.path.insert(0, str(Path(__file__).resolve().parent))
from zccache_contract import (
    ARCHIVE_EXT,
    CARGO_CHEF_BUNDLED_BINARY,
    CARGO_CHEF_LOCAL_DIR_ENV,
    CRGX_BUNDLED_BINARY,
    CRGX_LOCAL_DIR_ENV,
    MANIFEST_NAME,
    RELEASE_BUNDLED_BINARIES,
    locate_extracted_file,
    soldr_debug_info_entries,
    validate_release_manifest,
)


def _normalize_version(value: str) -> str:
    return value[1:] if value.startswith("v") else value


@dataclass(frozen=True)
class HostTarget:
    """The release target triple and the soldr binary name for this host."""

    triple: str
    binary_name: str


@dataclass(frozen=True)
class HttpHeader:
    name: str
    value: str


@dataclass(frozen=True)
class ReleaseAsset:
    name: str
    download_url: str | None


@dataclass(frozen=True)
class Release:
    tag_name: str
    assets: tuple[ReleaseAsset, ...]


class _HostArch(Enum):
    X86_64 = "x86_64"
    AARCH64 = "aarch64"


class _HostOs(Enum):
    LINUX = "linux"
    DARWIN = "darwin"
    WINDOWS = "windows"


@dataclass(frozen=True)
class _PlatformKey:
    os: _HostOs
    arch: _HostArch


_HOST_TARGETS: dict[_PlatformKey, HostTarget] = {
    # Linux gnu variant runs everywhere this action runs (the
    # GitHub-hosted Linux runners are glibc). musl variant exists
    # too but isn't needed here.
    _PlatformKey(_HostOs.LINUX, _HostArch.X86_64): HostTarget(
        "x86_64-unknown-linux-gnu", "soldr"
    ),
    _PlatformKey(_HostOs.LINUX, _HostArch.AARCH64): HostTarget(
        "aarch64-unknown-linux-gnu", "soldr"
    ),
    _PlatformKey(_HostOs.DARWIN, _HostArch.X86_64): HostTarget(
        "x86_64-apple-darwin", "soldr"
    ),
    _PlatformKey(_HostOs.DARWIN, _HostArch.AARCH64): HostTarget(
        "aarch64-apple-darwin", "soldr"
    ),
    _PlatformKey(_HostOs.WINDOWS, _HostArch.X86_64): HostTarget(
        "x86_64-pc-windows-msvc", "soldr.exe"
    ),
    _PlatformKey(_HostOs.WINDOWS, _HostArch.AARCH64): HostTarget(
        "aarch64-pc-windows-msvc", "soldr.exe"
    ),
}


# stringly: edge
def _is_windows() -> bool:
    return os.name == "nt"


def parse_host_arch(raw: str) -> _HostArch | None:
    lowered = raw.lower()
    if lowered in {"x86_64", "amd64"}:
        return _HostArch.X86_64
    if lowered in {"arm64", "aarch64"}:
        return _HostArch.AARCH64
    return None


def parse_host_os(raw: str) -> _HostOs | None:
    if raw == "Linux":
        return _HostOs.LINUX
    if raw == "Darwin":
        return _HostOs.DARWIN
    if raw == "Windows":
        return _HostOs.WINDOWS
    return None


def _detect_target() -> HostTarget:
    machine = platform.machine().lower()
    arch = parse_host_arch(machine)
    if arch is None:
        raise RuntimeError(f"unsupported architecture: {machine}")

    system = platform.system()
    host_os = parse_host_os(system)
    if host_os is None:
        raise RuntimeError(f"unsupported operating system: {system}")

    return _HOST_TARGETS[_PlatformKey(host_os, arch)]


def _release_url(repo: str, version: str) -> str:
    if version:
        tag = version if version.startswith("v") else f"v{version}"
        return f"https://api.github.com/repos/{repo}/releases/tags/{tag}"
    return f"https://api.github.com/repos/{repo}/releases/latest"


def _auth_token_for_repo(repo: str) -> str:
    explicit = _env.get(EnvKey.SETUP_SOLDR_GITHUB_TOKEN, "").strip()
    if explicit:
        return explicit

    token = _env.get(EnvKey.GITHUB_TOKEN, "").strip()
    if not token:
        return ""

    current_repo = _env.get(EnvKey.GITHUB_REPOSITORY, "").strip().lower()
    if current_repo == repo.strip().lower():
        return token
    return ""


def _request_headers(repo: str) -> tuple[HttpHeader, ...]:
    headers = [
        HttpHeader("Accept", "application/vnd.github+json"),
        HttpHeader("X-GitHub-Api-Version", "2022-11-28"),
        HttpHeader("User-Agent", "setup-soldr-action"),
    ]
    token = _auth_token_for_repo(repo)
    if token:
        headers.append(HttpHeader("Authorization", f"Bearer {token}"))
    return tuple(headers)


def _parse_release(raw: object) -> Release:
    if not isinstance(raw, dict):
        raise RuntimeError("release response was not a JSON object")
    assets: list[ReleaseAsset] = []
    for asset in raw.get("assets") or []:
        if not isinstance(asset, dict):
            continue
        url = asset.get("browser_download_url")
        assets.append(
            ReleaseAsset(
                name=str(asset.get("name", "")),
                download_url=None if url is None else str(url),
            )
        )
    return Release(tag_name=str(raw["tag_name"]), assets=tuple(assets))


def _fetch_release(repo: str, version: str) -> Release:
    request = urllib.request.Request(_release_url(repo, version))
    for header in _request_headers(repo):
        request.add_header(header.name, header.value)
    with urllib.request.urlopen(request, timeout=30) as response:
        return _parse_release(json.load(response))


def _installed_version(binary_path: Path) -> str | None:
    if not binary_path.exists():
        return None

    # A daemon inheriting a pipe can keep check_output waiting for EOF.
    # A regular file has no EOF dependency on descendants.
    with tempfile.TemporaryFile(mode="w+", encoding="utf-8") as captured:
        subprocess.run(
            [str(binary_path), "version", "--json"],
            stdout=captured,
            check=True,
            timeout=30,
        )
        captured.seek(0)
        output = captured.read()
    payload = json.loads(output)
    return str(payload["soldr_version"])


def _select_asset(release: Release, target: str) -> ReleaseAsset:
    suffix = f"-{target}.{ARCHIVE_EXT}"
    for asset in release.assets:
        if asset.name.endswith(suffix):
            if asset.download_url is None:
                raise RuntimeError(f"release asset {asset.name} has no download url")
            return asset
    raise RuntimeError(
        f"no release asset found for target {target} (looking for *{suffix})"
    )


def _extract_archive(archive_path: Path, out_dir: Path) -> None:
    """Extract a .tar.zst archive using the system tar's --zstd flag.

    Both GNU tar 1.31+ (Linux) and bsdtar (default on macOS / Windows)
    speak --zstd; the alternative `--use-compress-program=unzstd`
    path covers older GNU tar versions that may linger on long-lived
    runners. Last-resort fallback decompresses with the zstd CLI to a
    sibling .tar then untars that.
    """

    out_dir.mkdir(parents=True, exist_ok=True)
    attempts = (
        ["tar", "--zstd", "-xf", str(archive_path), "-C", str(out_dir)],
        [
            "tar",
            "--use-compress-program=unzstd",
            "-xf",
            str(archive_path),
            "-C",
            str(out_dir),
        ],
    )
    for cmd in attempts:
        result = subprocess.run(cmd, check=False, timeout=120)
        if result.returncode == 0:
            return
    intermediate = archive_path.with_suffix(archive_path.suffix + ".tar")
    subprocess.run(
        ["zstd", "-d", "-o", str(intermediate), str(archive_path)],
        check=True,
        timeout=120,
    )
    subprocess.run(
        ["tar", "-xf", str(intermediate), "-C", str(out_dir)],
        check=True,
        timeout=120,
    )
    try:
        intermediate.unlink()
    except OSError:
        pass


def _download_file(url: str, destination: Path) -> None:
    with (
        urllib.request.urlopen(url, timeout=120) as response,
        open(destination, "wb") as fh,
    ):
        shutil.copyfileobj(response, fh)


def _locate_binary(out_dir: Path, binary_name: str) -> Path:
    return locate_extracted_file(out_dir, binary_name)


def _bundled_files_present(install_dir: Path, bases: tuple[str, ...]) -> bool:
    binary_ext = ".exe" if _is_windows() else ""
    return all((install_dir / f"{base}{binary_ext}").is_file() for base in bases)


def _export_bundle_env(install_dir: Path) -> None:
    github_env = _env.get(EnvKey.GITHUB_ENV)
    if not github_env:
        return
    with open(github_env, "a", encoding="utf-8") as fh:
        if not _env.get(EnvKey(CRGX_LOCAL_DIR_ENV)) and _bundled_files_present(
            install_dir,
            (CRGX_BUNDLED_BINARY,),
        ):
            fh.write(f"{CRGX_LOCAL_DIR_ENV}={install_dir}\n")
        if not _env.get(EnvKey(CARGO_CHEF_LOCAL_DIR_ENV)) and _bundled_files_present(
            install_dir,
            (CARGO_CHEF_BUNDLED_BINARY,),
        ):
            fh.write(f"{CARGO_CHEF_LOCAL_DIR_ENV}={install_dir}\n")


def main() -> None:  # noqa: C901
    install_dir = Path(_env.require(EnvKey.SOLDR_INSTALL_DIR))
    install_dir.mkdir(parents=True, exist_ok=True)
    binary_name = "soldr.exe" if os.name == "nt" else "soldr"
    binary_path = install_dir / binary_name
    requested_version = _env.get(EnvKey.SETUP_SOLDR_VERSION, "").strip()

    current = _installed_version(binary_path)
    if current is not None:
        if not requested_version or _normalize_version(current) == _normalize_version(
            requested_version
        ):
            _export_bundle_env(install_dir)
            output = _env.get(EnvKey.GITHUB_OUTPUT)
            if output:
                with open(output, "a", encoding="utf-8") as fh:
                    fh.write(f"installed_version={current}\n")
            return

    repo = _env.get(EnvKey.SOLDR_REPO, "zackees/soldr").strip() or "zackees/soldr"
    host = _detect_target()
    target, binary_name = host.triple, host.binary_name
    release = _fetch_release(repo, requested_version)
    asset = _select_asset(release, target)
    asset_name, download_url = asset.name, str(asset.download_url)
    tag_name = release.tag_name
    binary_ext = ".exe" if os.name == "nt" else ""

    with tempfile.TemporaryDirectory() as tmp:
        tmp_dir = Path(tmp)
        archive_path = tmp_dir / asset_name
        extract_dir = tmp_dir / "extract"
        _download_file(download_url, archive_path)
        _extract_archive(archive_path, extract_dir)

        manifest_path = _locate_binary(extract_dir, MANIFEST_NAME)
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        validate_release_manifest(
            manifest,
            soldr_target=target,
            windows=os.name == "nt",
            extract_dir=extract_dir,
        )

        # Stage soldr.
        source = _locate_binary(extract_dir, binary_name)
        shutil.copy2(source, binary_path)
        if os.name != "nt":
            binary_path.chmod(
                binary_path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH
            )
        for entry in soldr_debug_info_entries(manifest):
            debug_src = _locate_binary(extract_dir, entry.name)
            shutil.copy2(debug_src, install_dir / entry.name)

        # Stage soldr-owned companion binaries next to soldr. zccache
        # itself is embedded; there is no standalone zccache binary to copy.
        companion_bases = (
            base
            for base in RELEASE_BUNDLED_BINARIES
            if base not in {"soldr", CRGX_BUNDLED_BINARY, CARGO_CHEF_BUNDLED_BINARY}
        )
        for base in companion_bases:
            file_name = f"{base}{binary_ext}"
            companion_src = _locate_binary(extract_dir, file_name)
            companion_dst = install_dir / file_name
            shutil.copy2(companion_src, companion_dst)
            if os.name != "nt":
                companion_dst.chmod(
                    companion_dst.stat().st_mode
                    | stat.S_IXUSR
                    | stat.S_IXGRP
                    | stat.S_IXOTH,
                )

        # Stage the bundled crgx next to soldr so the install dir
        # also doubles as SOLDR_CRGX_LOCAL_DIR for `soldr crgx ...`.
        crgx_file_name = f"{CRGX_BUNDLED_BINARY}{binary_ext}"
        crgx_src = _locate_binary(extract_dir, crgx_file_name)
        crgx_dst = install_dir / crgx_file_name
        shutil.copy2(crgx_src, crgx_dst)
        if os.name != "nt":
            crgx_dst.chmod(
                crgx_dst.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH,
            )

        # Stage bundled cargo-chef next to soldr so the install dir also
        # doubles as SOLDR_CARGO_CHEF_LOCAL_DIR for `soldr cook`.
        cargo_chef_file_name = f"{CARGO_CHEF_BUNDLED_BINARY}{binary_ext}"
        cargo_chef_src = _locate_binary(extract_dir, cargo_chef_file_name)
        cargo_chef_dst = install_dir / cargo_chef_file_name
        shutil.copy2(cargo_chef_src, cargo_chef_dst)
        if os.name != "nt":
            cargo_chef_dst.chmod(
                cargo_chef_dst.stat().st_mode
                | stat.S_IXUSR
                | stat.S_IXGRP
                | stat.S_IXOTH,
            )

        shutil.copy2(manifest_path, install_dir / MANIFEST_NAME)

    _export_bundle_env(install_dir)

    output = _env.get(EnvKey.GITHUB_OUTPUT)
    if output:
        with open(output, "a", encoding="utf-8") as fh:
            fh.write(f"installed_version={tag_name}\n")


if __name__ == "__main__":
    try:
        main()
    except (RuntimeError, urllib.error.URLError, subprocess.CalledProcessError) as exc:
        sys.exit(str(exc))
