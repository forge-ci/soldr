#!/usr/bin/env python3
from __future__ import annotations

import asyncio
import os
import shutil
import stat
import sys
from pathlib import Path
from typing import Protocol

sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "src"))
sys.path.insert(0, str(Path(__file__).resolve().parent))  # pyright: ignore[reportSysPathMutation]
from _bootstrap_tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncBootstrapToolsClient,
)

from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

TOOL_GROUPS = {
    "cargo": ["cargo"],
    "rust": ["cargo", "rustc", "rustfmt", "clippy-driver", "rustdoc"],
    "all": ["cargo", "rustc", "rustfmt", "clippy-driver", "rustdoc"],
}
RUSTUP_WHICH_TIMEOUT_SECS = 30


def _write_env(name: str, value: str) -> None:
    output = _env.get(EnvKey.GITHUB_ENV)
    if not output:
        return
    with open(output, "a", encoding="utf-8") as fh:
        fh.write(f"{name}={value}\n")


def _write_path(value: str) -> None:
    output = _env.get(EnvKey.GITHUB_PATH)
    if not output:
        return
    with open(output, "a", encoding="utf-8") as fh:
        fh.write(f"{value}\n")


def tool_env_name(tool: str) -> str:
    cleaned = "".join(ch.upper() if ch.isalnum() else "_" for ch in tool)
    return f"SOLDR_REAL_{cleaned}"


def parse_requested_tools(value: str) -> list[str]:
    normalized = value.strip().lower()
    if not normalized or normalized == "none" or _env.is_off_value(normalized):
        return []

    tools: list[str] = []
    for part in value.split(","):
        token = part.strip().lower()
        if not token:
            continue
        expanded = TOOL_GROUPS.get(token, [token])
        for tool in expanded:
            if tool not in tools:
                tools.append(tool)
    return tools


async def resolve_tool_async(
    tool: str,
    *,
    client: AsyncBootstrapToolsClient | None = None,
) -> str:
    rustup = shutil.which("rustup")
    if rustup:
        active_client = client or AsyncBootstrapToolsClient()
        resolved = await active_client.rustup_which(
            rustup,
            tool,
            deadline_secs=float(RUSTUP_WHICH_TIMEOUT_SECS),
        )
        if resolved:
            return resolved

    path = shutil.which(tool)
    if path:
        return path

    raise RuntimeError(
        f"setup-soldr could not resolve requested tool shim target: {tool}"
    )


def resolve_tool(
    tool: str,
    *,
    client: AsyncBootstrapToolsClient | None = None,
) -> str:
    return asyncio.run(resolve_tool_async(tool, client=client))


def write_unix_shim(path: Path, soldr_path: str, tool: str) -> None:
    path.write_text(
        f'#!/bin/sh\nexec {sh_quote(soldr_path)} {sh_quote(tool)} "$@"\n',
        encoding="utf-8",
    )
    path.chmod(path.stat().st_mode | stat.S_IEXEC)


def write_windows_shim(path: Path, soldr_path: str, tool: str) -> None:
    path.write_text(
        f'@echo off\r\n"{soldr_path}" {tool} %*\r\n',
        encoding="utf-8",
    )


def sh_quote(value: str) -> str:
    return "'" + value.replace("'", "'\"'\"'") + "'"


# stringly: edge
def _is_windows() -> bool:
    return os.name == "nt"


class ResolveTool(Protocol):
    """`resolve_tool_async`: the real path of a tool the shim forwards to."""

    async def __call__(
        self, tool: str, /, *, client: AsyncBootstrapToolsClient | None = None
    ) -> str: ...


async def install_shims_async(
    shim_dir: Path,
    soldr_path: str,
    tools: list[str],
    *,
    client: AsyncBootstrapToolsClient | None = None,
    resolver: ResolveTool = resolve_tool_async,
) -> None:
    shim_dir.mkdir(parents=True, exist_ok=True)
    for tool in tools:
        real_tool = await resolver(tool, client=client)
        _write_env(tool_env_name(tool), real_tool)

        if _is_windows():
            write_windows_shim(shim_dir / f"{tool}.cmd", soldr_path, tool)
        else:
            write_unix_shim(shim_dir / tool, soldr_path, tool)

    if tools:
        _write_path(str(shim_dir))


def install_shims(
    shim_dir: Path,
    soldr_path: str,
    tools: list[str],
    *,
    client: AsyncBootstrapToolsClient | None = None,
) -> None:
    asyncio.run(install_shims_async(shim_dir, soldr_path, tools, client=client))


async def main_async(
    client: AsyncBootstrapToolsClient | None = None,
    *,
    resolver: ResolveTool = resolve_tool_async,
) -> None:
    tools = parse_requested_tools(_env.get(EnvKey.SETUP_SOLDR_TOOL_SHIMS, "false"))
    if not tools:
        return

    soldr_path = _env.require(EnvKey.SETUP_SOLDR_PATH)
    shim_dir = Path(_env.require(EnvKey.SETUP_SOLDR_SHIM_DIR))
    await install_shims_async(
        shim_dir, soldr_path, tools, client=client, resolver=resolver
    )


def main(
    client: AsyncBootstrapToolsClient | None = None,
    *,
    resolver: ResolveTool = resolve_tool_async,
) -> None:
    asyncio.run(main_async(client=client, resolver=resolver))


if __name__ == "__main__":
    main()
