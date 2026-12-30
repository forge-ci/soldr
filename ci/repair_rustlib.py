"""Repair an incomplete cached Windows GNU rustlib in the setup-action smoke job.

The action's Rustup home can report this target as installed while its rustlib
is absent. Keep the toolchain-doctor test strict: restore the target and verify
that the doctor succeeds before the dogfood test suite starts.
"""

from __future__ import annotations

import asyncio
import json
import sys
import tomllib
from dataclasses import dataclass
from pathlib import Path

_REPO_ROOT = Path(__file__).resolve().parents[1]
for _p in (_REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncSoldrClient,
    SoldrRustupToolchainInstallRequest,
    StdioMode,
)

from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

TARGET = "x86_64-pc-windows-gnu"


@dataclass(frozen=True)
class _ToolchainSpec:
    channel: str
    profile: str
    components: tuple[str, ...]


# pyrighter: edge
def _parse_toolchain_toml(path: Path) -> _ToolchainSpec:
    with path.open("rb") as stream:
        toolchain = tomllib.load(stream)["toolchain"]
    return _ToolchainSpec(
        channel=str(toolchain["channel"]),
        profile=str(toolchain["profile"]),
        components=tuple(str(c) for c in toolchain.get("components", [])),
    )


@dataclass(frozen=True)
class DoctorResult:
    status: int
    corrupted: tuple[str, ...]


def parse_doctor_corrupted_targets(stdout: str) -> tuple[str, ...]:
    report = json.loads(stdout)
    probes = report["probes"]
    rustlib = next(probe for probe in probes if probe["name"] == "rustlib-integrity")
    corrupted = rustlib["details"].get("corrupted_targets", [])
    if not isinstance(corrupted, list) or not all(
        isinstance(item, str) for item in corrupted
    ):
        raise ValueError("invalid corrupted_targets in toolchain doctor report")
    return tuple(corrupted)


async def doctor_async(*, client: AsyncSoldrClient | None = None) -> DoctorResult:
    active = client or AsyncSoldrClient()
    process = await active.toolchain_doctor_json()
    stdout = process.stdout
    stderr = process.stderr
    try:
        corrupted = parse_doctor_corrupted_targets(stdout)
    except (
        json.JSONDecodeError,
        KeyError,
        StopIteration,
        TypeError,
        ValueError,
    ) as error:
        raise RuntimeError(
            f"could not read soldr toolchain doctor report: {error}\n"
            f"stdout: {stdout}\nstderr: {stderr}"
        ) from error
    return DoctorResult(process.returncode, corrupted)


def doctor() -> DoctorResult:
    return asyncio.run(doctor_async())


def main() -> int:
    initial = doctor()
    if not initial.corrupted:
        if initial.status != 0:
            print(
                "soldr toolchain doctor failed for a reason other than rustlib integrity",
                file=sys.stderr,
            )
        return initial.status
    if initial.corrupted != (TARGET,):
        print(
            f"unexpected corrupt rustlib targets: {initial.corrupted}", file=sys.stderr
        )
        return 1

    rustup_home = Path(_env.get(EnvKey.RUSTUP_HOME, ""))
    if (
        rustup_home.name not in ("rustup-home", "rustup")
        or rustup_home.parent.name != "setup-soldr-action-state"
    ):
        raise RuntimeError(
            "refusing to replace a toolchain outside the setup action state"
        )
    spec = _parse_toolchain_toml(Path("rust-toolchain.toml"))
    channel = spec.channel
    if channel != _env.get(EnvKey.RUSTUP_TOOLCHAIN):
        raise RuntimeError("setup action toolchain differs from rust-toolchain.toml")

    print(f"reinstalling cached toolchain {channel} for {TARGET}", flush=True)
    client = AsyncSoldrClient()

    async def _reinstall() -> DoctorResult:
        await client.rustup_toolchain_uninstall(channel, stdio_mode=StdioMode.INHERIT)
        await client.rustup_toolchain_install(
            SoldrRustupToolchainInstallRequest(
                channel=channel,
                profile=spec.profile,
                targets=(TARGET,),
                components=spec.components,
            ),
            stdio_mode=StdioMode.INHERIT,
        )
        return await doctor_async(client=client)

    repaired = asyncio.run(_reinstall())
    if repaired.status != 0 or repaired.corrupted:
        print(
            f"rustlib repair did not pass toolchain doctor: {repaired.corrupted}",
            file=sys.stderr,
        )
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
