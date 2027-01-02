#!/usr/bin/env python3
"""Install and smoke-test the release wheel on its build runner.

This gate verifies the installed ``soldr`` console script, rather than merely
asserting that Maturin emitted a wheel.  It catches the soldr#1140 stub-binary
regression and the soldr#1202 ``version --json`` dispatch regression before a
wheel reaches PyPI.

Usage (CI):
    python3 .github/scripts/smoke_release_wheel.py --expected-version v0.9.2
"""

# pyright: strict

from __future__ import annotations

import argparse
import asyncio
import sys
from enum import Enum
from pathlib import Path
from typing import NamedTuple

# Ensure sibling and source-relative imports resolve under `python -I` too.
_BOOT_ROOT = Path(__file__).resolve().parents[2]
for _p in (
    Path(__file__).resolve().parent,
    _BOOT_ROOT / "src",
    _BOOT_ROOT / "ci",
):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncCommandTransport,
    AsyncSoldrClient,
    AsyncSoldrError,
    AsyncSoldrOptions,
    AsyncUvClient,
    AsyncUvError,
    RequirementSpec,
    SoldrVersionJsonRequest,
    SoldrVersionRequest,
    StdioMode,
    UvPipInstallRequest,
    UvVenvRequest,
)
from release_artifacts import (  # noqa: E402  # pylint: disable=wrong-import-position
    normalized_release_version,
    version_json_status,
)
from smoke_published_dylint import (  # noqa: E402  # pylint: disable=wrong-import-position
    PublishedDylintSmokeError,
    prove_first_command_starts_daemon,
)


class WheelSmokeError(RuntimeError):
    """The release wheel cannot be installed or fails its CLI contract."""


def collect_wheels(dist: Path) -> list[Path]:
    wheels = sorted(dist.glob("*.whl"))
    if not wheels:
        raise WheelSmokeError(f"no wheels in {dist} - maturin produced nothing?")
    return wheels


def console_script(venv: Path) -> Path:
    """Locate the installed console entry point on Unix and Windows virtualenvs."""
    candidates = [venv / "bin" / "soldr", venv / "Scripts" / "soldr.exe"]
    found = next((candidate for candidate in candidates if candidate.is_file()), None)
    if found is None:
        raise WheelSmokeError(
            f"wheel install did not create a soldr console script in {venv}"
        )
    return found


def version_problem(output: str) -> str | None:
    if output.startswith("soldr "):
        return None
    return "wheel's 'soldr --version' output did not start with 'soldr ' — likely shipping a stub binary (soldr#1140)."


class _VersionJsonStatus(Enum):
    OK = "ok"
    EMPTY = "empty"
    MISMATCH = "mismatch"
    INVALID = "invalid"


# stringly: edge
def _parse_version_json_status(raw: str | None) -> _VersionJsonStatus:
    if raw is None:
        return _VersionJsonStatus.OK
    for member in _VersionJsonStatus:
        if member.value == raw:
            return member
    return _VersionJsonStatus.INVALID


def version_json_problem(output: str, expected_version: str) -> str | None:
    status = _parse_version_json_status(version_json_status(output, expected_version))
    if status is _VersionJsonStatus.EMPTY:
        return "wheel's 'soldr version --json' produced empty stdout (soldr#1202)."
    if status in (_VersionJsonStatus.MISMATCH, _VersionJsonStatus.INVALID):
        return (
            "wheel's 'soldr version --json' output does not include "
            f"soldr_version={expected_version} (soldr#1202)."
        )
    return None


async def smoke_wheel_async(
    *,
    expected_version: str,
    dist: Path,
    venv: Path,
    uv_transport: AsyncCommandTransport | None = None,
    soldr_transport: AsyncCommandTransport | None = None,
) -> None:
    wheels = collect_wheels(dist)
    uv = AsyncUvClient(transport=uv_transport)
    try:
        await uv.venv(UvVenvRequest(venv_dir=venv), stdio_mode=StdioMode.INHERIT)
        await uv.pip_install(
            UvPipInstallRequest(
                python=venv,
                requirements=tuple(RequirementSpec(str(wheel)) for wheel in wheels),
            ),
            stdio_mode=StdioMode.INHERIT,
        )
    except AsyncUvError as error:
        raise WheelSmokeError(f"wheel install failed: {error}") from error

    soldr_path = console_script(venv)
    soldr = AsyncSoldrClient(
        AsyncSoldrOptions(program=str(soldr_path)),
        transport=soldr_transport,
    )
    try:
        version_res = await soldr.execute(SoldrVersionRequest(), check=True)
    except AsyncSoldrError as error:
        raise WheelSmokeError(f"wheel CLI probe failed ({error})") from error
    version_output = version_res.stdout
    problem = version_problem(version_output)
    if problem:
        raise WheelSmokeError(problem)
    print(f"wheel smoke test — soldr --version output: {version_output.strip()}")

    try:
        json_res = await soldr.execute(SoldrVersionJsonRequest(), check=True)
    except AsyncSoldrError as error:
        raise WheelSmokeError(f"wheel CLI probe failed ({error})") from error
    json_output = json_res.stdout
    problem = version_json_problem(
        json_output, normalized_release_version(expected_version)
    )
    if problem:
        raise WheelSmokeError(problem)
    print(f"wheel smoke test — soldr version --json output: {json_output.strip()}")


def smoke_wheel(*, expected_version: str, dist: Path, venv: Path) -> None:
    asyncio.run(
        smoke_wheel_async(expected_version=expected_version, dist=dist, venv=venv)
    )
    try:
        prove_first_command_starts_daemon(console_script(venv))
    except PublishedDylintSmokeError as error:
        raise WheelSmokeError(str(error)) from error


class CliArgs(NamedTuple):
    expected_version: str
    dist: Path
    venv: Path


def parse_cli(argv: list[str] | None = None) -> CliArgs:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--expected-version", required=True)
    parser.add_argument("--dist", type=Path, default=Path("dist"))
    parser.add_argument("--venv", type=Path, default=Path(".venv"))
    raw = parser.parse_args(argv)
    return CliArgs(expected_version=raw.expected_version, dist=raw.dist, venv=raw.venv)


def main(argv: list[str] | None = None) -> int:
    args = parse_cli(argv)
    try:
        smoke_wheel(
            expected_version=args.expected_version, dist=args.dist, venv=args.venv
        )
    except (OSError, WheelSmokeError) as error:
        print(str(error), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
