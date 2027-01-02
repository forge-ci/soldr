#!/usr/bin/env python3
"""Smoke-test a musllinux release wheel in a stock Alpine container.

This is the downstream proof that pip sees the PEP 656 wheel tag and installs
its binary rather than falling back to a source build.  It also exercises the
installed console script's ``--version`` and ``version --json`` contracts.

Usage (CI):
    python3 .github/scripts/smoke_musllinux_wheel.py --expected-version v0.9.2
"""

# pyright: strict

from __future__ import annotations

import argparse
import asyncio
import sys
from pathlib import Path
from typing import NamedTuple

_SCRIPT_DIR = Path(__file__).resolve().parent
_REPO_ROOT = _SCRIPT_DIR.parents[1]
for _p in (_SCRIPT_DIR, _REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncDockerClient,
    AsyncDockerError,
    AsyncDockerManifest,
    BindMount,
    ContainerPath,
    DockerEnvVar,
    DockerRunRequest,
    ImageRef,
    StdioMode,
)
from _tools.async_docker_types import (  # noqa: E402  # pylint: disable=wrong-import-position
    MountSource,
)
from release_artifacts import (  # noqa: E402  # pylint: disable=wrong-import-position
    normalized_release_version,
)

ALPINE_IMAGE = "alpine:3.20"
ALPINE_SMOKE = r"""apk add --no-cache python3 py3-pip
python3 -m venv /tmp/venv
. /tmp/venv/bin/activate
pip install --no-index --only-binary=:all: --find-links /dist "soldr==${EXPECTED_VERSION}"
out="$(soldr --version)"
printf "alpine wheel smoke test - soldr --version output: %s\n" "$out"
case "$out" in
  "soldr "*) ;;
  *) echo "ERROR: soldr --version output did not start with soldr " >&2; exit 1 ;;
esac
json_out="$(soldr version --json)"
test -n "$json_out"
printf "alpine wheel smoke test - soldr version --json output: %s\n" "$json_out"
compact="$(printf "%s" "$json_out" | tr -d " \n\r\t")"
case "$compact" in
  *"\"soldr_version\":\"${EXPECTED_VERSION}\""*) ;;
  *) echo "ERROR: soldr version --json did not include soldr_version=${EXPECTED_VERSION}" >&2; exit 1 ;;
esac"""


class MusllinuxWheelSmokeError(RuntimeError):
    """The Alpine wheel smoke could not mount the staged release wheels."""


def _make_client() -> AsyncDockerClient:
    return AsyncDockerClient()


def expected_version(version: str) -> str:
    return normalized_release_version(version)


def _smoke_request(*, expected: str, dist: Path) -> DockerRunRequest:
    resolved_dist = dist.resolve()
    return DockerRunRequest(
        image=ImageRef(ALPINE_IMAGE),
        command=("sh", "-euxc", ALPINE_SMOKE),
        remove=True,
        env_vars=(DockerEnvVar("EXPECTED_VERSION", expected),),
        bind_mounts=(
            BindMount(
                source=MountSource(str(resolved_dist)),
                target=ContainerPath("/dist"),
                read_only=True,
            ),
        ),
    )


def docker_command(*, expected: str, dist: Path) -> list[str]:
    return list(
        AsyncDockerManifest().render(_smoke_request(expected=expected, dist=dist)).argv
    )


async def smoke_musllinux_wheel_async(
    *,
    expected: str,
    dist: Path,
    client: AsyncDockerClient | None = None,
) -> None:
    if not dist.is_dir():
        raise MusllinuxWheelSmokeError(f"wheel dist directory does not exist: {dist}")
    docker = client or _make_client()
    await docker.run(
        _smoke_request(expected=expected, dist=dist),
        deadline_secs=600.0,
        stdio_mode=StdioMode.INHERIT,
        check=True,
    )


def smoke_musllinux_wheel(
    *,
    expected: str,
    dist: Path,
    client: AsyncDockerClient | None = None,
) -> None:
    asyncio.run(
        smoke_musllinux_wheel_async(expected=expected, dist=dist, client=client)
    )


class _CliArgs(NamedTuple):
    expected_version: str
    dist: Path


def parse_cli_args(parser: argparse.ArgumentParser, argv: list[str] | None) -> _CliArgs:
    raw = parser.parse_args(argv)
    return _CliArgs(expected_version=raw.expected_version, dist=raw.dist)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--expected-version", required=True)
    parser.add_argument("--dist", type=Path, default=Path("dist"))
    args = parse_cli_args(parser, argv)
    try:
        smoke_musllinux_wheel(
            expected=expected_version(args.expected_version),
            dist=args.dist,
        )
    except (MusllinuxWheelSmokeError, AsyncDockerError, OSError) as error:
        print(str(error), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
