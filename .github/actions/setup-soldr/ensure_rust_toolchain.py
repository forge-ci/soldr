#!/usr/bin/env python3
from __future__ import annotations

import asyncio
import json
import os
import platform
import shutil
import stat
import sys
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import Protocol

sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "src"))
sys.path.insert(0, str(Path(__file__).resolve().parent))  # pyright: ignore[reportSysPathMutation]
import _network  # noqa: E402  # pylint: disable=wrong-import-position
from _bootstrap_tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncBootstrapToolsClient,
)

from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position


def append_github_env(name: EnvKey, value: str) -> None:
    output = _env.get(EnvKey.GITHUB_ENV)
    if not output:
        return
    with open(output, "a", encoding="utf-8") as fh:
        fh.write(f"{name.value}={value}\n")


class _HostOs(Enum):
    WINDOWS = "windows"
    DARWIN = "darwin"
    LINUX = "linux"


class _HostArch(Enum):
    X86_64 = "x86_64"
    AARCH64 = "aarch64"
    X86 = "x86"


@dataclass(frozen=True)
class _PlatformKey:
    host_os: _HostOs
    host_arch: _HostArch


_RUSTUP_TRIPLES: dict[_PlatformKey, str] = {
    _PlatformKey(_HostOs.WINDOWS, _HostArch.X86_64): "x86_64-pc-windows-msvc",
    _PlatformKey(_HostOs.WINDOWS, _HostArch.AARCH64): "aarch64-pc-windows-msvc",
    _PlatformKey(_HostOs.WINDOWS, _HostArch.X86): "i686-pc-windows-msvc",
    _PlatformKey(_HostOs.DARWIN, _HostArch.AARCH64): "aarch64-apple-darwin",
    _PlatformKey(_HostOs.DARWIN, _HostArch.X86_64): "x86_64-apple-darwin",
    _PlatformKey(_HostOs.LINUX, _HostArch.X86_64): "x86_64-unknown-linux-gnu",
    _PlatformKey(_HostOs.LINUX, _HostArch.AARCH64): "aarch64-unknown-linux-gnu",
    _PlatformKey(_HostOs.LINUX, _HostArch.X86): "i686-unknown-linux-gnu",
}


# stringly: edge
def _is_windows() -> bool:
    return os.name == "nt"


def parse_host_os(raw: str) -> _HostOs | None:
    lowered = raw.lower()
    if lowered == "windows":
        return _HostOs.WINDOWS
    if lowered == "darwin":
        return _HostOs.DARWIN
    if lowered == "linux":
        return _HostOs.LINUX
    return None


def parse_host_arch(raw: str) -> _HostArch | None:
    lowered = raw.lower()
    if lowered in {"amd64", "x86_64"}:
        return _HostArch.X86_64
    if lowered in {"arm64", "aarch64"}:
        return _HostArch.AARCH64
    if lowered in {"x86", "i386", "i686"}:
        return _HostArch.X86
    return None


class HostText(Protocol):
    """`platform.system` or `platform.machine`: the host's name as text."""

    def __call__(self) -> str: ...


def rustup_init_target_triple(
    *,
    host_system: HostText = platform.system,
    host_machine: HostText = platform.machine,
) -> str:
    system = host_system().lower()
    machine = host_machine().lower()
    host_os = parse_host_os(system)
    host_arch = parse_host_arch(machine)
    triple = (
        _RUSTUP_TRIPLES.get(_PlatformKey(host_os, host_arch))
        if host_os is not None and host_arch is not None
        else None
    )
    if triple is not None:
        return triple
    raise RuntimeError(f"unsupported platform for rustup bootstrap: {system}/{machine}")


def rustup_init_url(
    *,
    host_system: HostText = platform.system,
    host_machine: HostText = platform.machine,
) -> str:
    target = rustup_init_target_triple(
        host_system=host_system, host_machine=host_machine
    )
    suffix = ".exe" if target.endswith("windows-msvc") else ""
    return f"https://static.rust-lang.org/rustup/dist/{target}/rustup-init{suffix}"


def download_rustup_init(
    destination_dir: Path, *, network: _network.Network = _network.NETWORK
) -> Path:
    filename = "rustup-init.exe" if _is_windows() else "rustup-init"
    destination = destination_dir / filename
    if destination.exists():
        return destination

    url = rustup_init_url()
    temp_destination = destination.with_name(f"{destination.name}.tmp")
    try:
        _network.download(url, temp_destination, timeout=30, network=network)
        temp_destination.replace(destination)
    except OSError as exc:
        if temp_destination.exists():
            temp_destination.unlink()
        raise RuntimeError(
            f"setup-soldr failed to download rustup-init from {url}: {exc}"
        ) from exc

    if not _is_windows():
        destination.chmod(destination.stat().st_mode | stat.S_IEXEC)

    return destination


class Which(Protocol):
    """`shutil.which`: the path of a command on PATH, or None."""

    def __call__(self, name: str, /) -> str | None: ...


class DownloadRustupInit(Protocol):
    """`download_rustup_init`: fetch rustup-init into a directory and return it."""

    def __call__(self, destination_dir: Path, /) -> Path: ...


@dataclass(frozen=True)
class BootstrapTools:
    """The host lookups the bootstrap makes; each default is the real one.

    Build the real set with no arguments.
    """

    which: Which = shutil.which
    download_rustup_init: DownloadRustupInit = download_rustup_init


async def ensure_rustup_available_async(
    soldr_root: Path,
    *,
    client: AsyncBootstrapToolsClient | None = None,
    tools: BootstrapTools | None = None,
) -> str:
    tools = BootstrapTools() if tools is None else tools
    rustup = tools.which("rustup")
    if rustup is not None:
        return rustup

    installer_dir = soldr_root / "cache"
    installer_dir.mkdir(parents=True, exist_ok=True)
    installer = Path(tools.download_rustup_init(installer_dir))
    active_client = client or AsyncBootstrapToolsClient()
    await active_client.rustup_init(installer, deadline_secs=600.0, echo=True)

    rustup = tools.which("rustup")
    if rustup is None:
        sys.exit("setup-soldr failed to bootstrap rustup on the runner")

    return rustup


def ensure_rustup_available(
    soldr_root: Path,
    *,
    client: AsyncBootstrapToolsClient | None = None,
    tools: BootstrapTools | None = None,
) -> str:
    tools = BootstrapTools() if tools is None else tools
    return asyncio.run(
        ensure_rustup_available_async(soldr_root, client=client, tools=tools)
    )


# pyrighter: edge
def _parse_json_str_tuple(raw: str) -> tuple[str, ...]:
    loaded: object = json.loads(raw)
    if not isinstance(loaded, list):
        return ()
    return tuple(str(item) for item in loaded)


async def main_async(
    client: AsyncBootstrapToolsClient | None = None,
    *,
    tools: BootstrapTools | None = None,
) -> None:
    tools = BootstrapTools() if tools is None else tools
    active_client = client or AsyncBootstrapToolsClient()
    cargo_home = Path(_env.require(EnvKey.CARGO_HOME))
    rustup_home = Path(_env.require(EnvKey.RUSTUP_HOME))
    soldr_root = Path(_env.require(EnvKey.SOLDR_CACHE_DIR))
    bin_dir = Path(cargo_home / "bin")

    for path in (
        cargo_home,
        rustup_home,
        soldr_root,
        soldr_root / "cache",
        soldr_root / "bin",
        bin_dir,
    ):
        path.mkdir(parents=True, exist_ok=True)

    rustup = await ensure_rustup_available_async(
        soldr_root, client=active_client, tools=tools
    )

    channel = _env.get(EnvKey.SETUP_SOLDR_TOOLCHAIN_CHANNEL, "").strip() or "stable"
    profile = _env.get(EnvKey.SETUP_SOLDR_TOOLCHAIN_PROFILE, "").strip() or "minimal"
    components = _parse_json_str_tuple(
        _env.get(EnvKey.SETUP_SOLDR_TOOLCHAIN_COMPONENTS, "[]")
    )
    targets = _parse_json_str_tuple(
        _env.get(EnvKey.SETUP_SOLDR_TOOLCHAIN_TARGETS, "[]")
    )

    await active_client.rustup_set_profile(
        rustup, profile, deadline_secs=600.0, echo=True
    )
    await active_client.rustup_toolchain_install(
        rustup,
        channel,
        profile,
        components=components,
        targets=targets,
        deadline_secs=600.0,
        echo=True,
    )
    await active_client.rustup_default(rustup, channel, deadline_secs=600.0, echo=True)
    _env.set_value(EnvKey.RUSTUP_TOOLCHAIN, channel)
    append_github_env(EnvKey.RUSTUP_TOOLCHAIN, channel)

    cargo = tools.which("cargo")
    rustc = tools.which("rustc")
    if cargo is None or rustc is None:
        sys.exit(
            "setup-soldr failed to expose cargo/rustc after rustup configured the toolchain"
        )

    await active_client.cargo_version(cargo, deadline_secs=600.0, echo=True)
    await active_client.rustc_version(rustc, deadline_secs=600.0, echo=True)

    output = _env.get(EnvKey.GITHUB_OUTPUT)
    if output:
        with open(output, "a", encoding="utf-8") as fh:
            fh.write(f"toolchain={channel}\n")


def main(
    client: AsyncBootstrapToolsClient | None = None,
    *,
    tools: BootstrapTools | None = None,
) -> None:
    tools = BootstrapTools() if tools is None else tools
    asyncio.run(main_async(client=client, tools=tools))


if __name__ == "__main__":
    try:
        main()
    except (RuntimeError, OSError) as exc:
        sys.exit(str(exc))
