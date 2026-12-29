#!/usr/bin/env python3
# pyright: strict

from __future__ import annotations

import asyncio
import json
import sys
from collections.abc import Mapping
from pathlib import Path
from typing import cast

sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "src"))
sys.path.insert(0, str(Path(__file__).resolve().parent))  # pyright: ignore[reportSysPathMutation]
from _bootstrap_tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncBootstrapToolsClient,
    BootstrapToolError,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position


def _is_transient_zccache_status_failure(exc: BootstrapToolError) -> bool:
    combined = "\n".join(
        part for part in (exc.stdout, exc.stderr, exc.detail) if part
    ).lower()
    return "zccache status failed" in combined and "daemon not running" in combined


async def main_async(client: AsyncBootstrapToolsClient | None = None) -> None:
    active_client = client or AsyncBootstrapToolsClient()
    binary = _env.require(EnvKey.SETUP_SOLDR_PATH)
    output_path = _env.require(EnvKey.GITHUB_OUTPUT)

    version_json = await active_client.soldr_version_json(binary, deadline_secs=30.0)
    raw_payload: object = json.loads(version_json)
    if not isinstance(raw_payload, Mapping):
        raise RuntimeError("soldr version --json did not return a JSON object")
    payload = cast(Mapping[str, object], raw_payload)

    with open(output_path, "a", encoding="utf-8") as fh:
        fh.write(f"soldr_version={payload['soldr_version']}\n")

    await active_client.cargo_version(deadline_secs=30.0, echo=True)
    await active_client.rustc_version(deadline_secs=30.0, echo=True)
    try:
        await active_client.soldr_status_json("soldr", deadline_secs=30.0)
    except BootstrapToolError as exc:
        if not _is_transient_zccache_status_failure(exc):
            raise


def main(client: AsyncBootstrapToolsClient | None = None) -> None:
    asyncio.run(main_async(client=client))


if __name__ == "__main__":
    try:
        main()
    except BootstrapToolError as exc:
        # Captured probes must replay their diagnostics at the action boundary.
        wrote = False
        for diagnostic in (exc.stdout, exc.stderr):
            if diagnostic:
                sys.stderr.write(diagnostic)
                wrote = True
        if not wrote:
            sys.stderr.write(f"{exc}\n")
        sys.exit(exc.returncode if exc.returncode is not None else 1)
    except RuntimeError as exc:
        sys.exit(str(exc))
