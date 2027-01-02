#!/usr/bin/env python3
"""Smoke-test a Linux binary inside an old-glibc container (soldr#1060).

`verify_glibc_baseline.py` proves a binary's *declared* symbol floor by
reading its dynamic-symbol version requirements with `readelf -V`. That is
necessary but not sufficient: a binary can satisfy every individual symbol
check and still fail to actually start on an old distro for a reason
`readelf` cannot see (a missing shared library entirely, a loader quirk, a
syscall that behaves differently at runtime). soldr#1060 item 3 asks for
"the -gnu artifact actually launches on a glibc-2.17-era environment" as a
real end-to-end check, not just a static one.

This script runs the binary's `--version` inside a container old enough to
carry glibc 2.17 (`quay.io/pypa/manylinux2014_x86_64`, itself built on
CentOS 7 / glibc 2.17 -- the same baseline the `manylinux_2_17` wheel tag
and soldr's own glibc ceiling name) and asserts it exits 0 and prints
something. It never tries to interpret glibc symbol versions itself --
that stays `verify_glibc_baseline.py`'s job -- it only proves the binary
*runs*.

Usage:
    python3 .github/scripts/glibc_container_smoke.py <binary> [<binary> ...]
    python3 .github/scripts/glibc_container_smoke.py --image IMAGE <binary>

Exits non-zero if docker is unavailable, the container cannot be started, or
any binary fails to run inside it.
"""

# pyright: strict

from __future__ import annotations

import argparse
import asyncio
import shlex
import sys
from collections.abc import Callable
from pathlib import Path
from typing import NamedTuple

_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (_REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncDockerClient,
    AsyncDockerError,
    AsyncDockerErrorKind,
    BindMount,
    ContainerPath,
    DockerPlatform,
    DockerRunRequest,
    ImageRef,
)
from _tools.async_docker_types import (  # noqa: E402  # pylint: disable=wrong-import-position
    MountSource,
)

# CentOS 7 based, glibc 2.17 -- the exact floor soldr#1060 targets and the
# same baseline `manylinux_2_17` names. Pulled from quay.io (not Docker Hub)
# because it is the canonical home for PyPA's manylinux images and does not
# hit Docker Hub's anonymous-pull rate limit on shared CI runners.
DEFAULT_IMAGE = "quay.io/pypa/manylinux2014_x86_64"
PLATFORM = DockerPlatform("linux/amd64")
# Cold Dell job daemons may need minutes to transfer and extract ~400 MB.
PULL_DEADLINE_SECS = 900.0
RUN_DEADLINE_SECS = 300.0


def _make_client() -> AsyncDockerClient:
    return AsyncDockerClient()


def _smoke_request(binary: Path, image: str) -> DockerRunRequest:
    mount_target = ContainerPath("/soldr-under-test")
    return DockerRunRequest(
        image=ImageRef(image),
        command=(mount_target.value, "--version"),
        remove=True,
        platform=PLATFORM,
        require_local_image=True,
        bind_mounts=(
            BindMount(
                source=MountSource(str(binary.resolve())),
                target=mount_target,
                read_only=True,
            ),
        ),
    )


async def run_smoke_async(
    binary: Path,
    image: str,
    *,
    client: AsyncDockerClient | None = None,
) -> None:
    if not binary.is_file():
        raise SystemExit(f"glibc_container_smoke: no such file: {binary}")

    docker = client or _make_client()
    request = _smoke_request(binary, image)
    try:
        if await docker.image_inspect(request.image, deadline_secs=30.0) is None:
            print(
                f"glibc_container_smoke: pulling {image} for {PLATFORM.value} (budget {PULL_DEADLINE_SECS:g}s)",
                flush=True,
            )
            await docker.image_pull(
                request.image, platform=PLATFORM, deadline_secs=PULL_DEADLINE_SECS
            )
        plan = docker.manifest.render(request)
        print(f"glibc_container_smoke: $ {shlex.join(plan.argv)}", flush=True)
        result = await docker.run(request, deadline_secs=RUN_DEADLINE_SECS, check=False)
    except AsyncDockerError as exc:
        if exc.kind is AsyncDockerErrorKind.UNAVAILABLE:
            raise SystemExit("glibc_container_smoke: docker is not on PATH") from exc
        raise SystemExit(f"glibc_container_smoke: {exc}") from exc
    print(result.stdout, end="")
    print(result.stderr, end="", file=sys.stderr)
    if result.returncode != 0:
        raise SystemExit(
            f"glibc_container_smoke: {binary} failed to run inside {image} "
            f"(exit {result.returncode}). This is the exact failure mode "
            "soldr#1060 item 3 names: a -gnu artifact whose glibc-baseline "
            "check passes statically but cannot actually start on an "
            "old-glibc host."
        )
    if not result.stdout.strip():
        raise SystemExit(
            f"glibc_container_smoke: {binary} exited 0 inside {image} but "
            "printed nothing to stdout -- `--version` should always print a "
            "version string, so an empty result is itself suspicious rather "
            "than a pass."
        )
    print(
        f"glibc_container_smoke: {binary} ran successfully inside {image} "
        f"-> {result.stdout.strip()!r}"
    )


def run_smoke(
    binary: Path, image: str, *, client: AsyncDockerClient | None = None
) -> None:
    asyncio.run(run_smoke_async(binary, image, client=client))


async def _main_async(
    binaries: list[Path],
    image: str,
    *,
    make_client: Callable[[], AsyncDockerClient] = _make_client,
) -> int:
    docker = make_client()
    try:
        for binary in binaries:
            await run_smoke_async(binary, image, client=docker)
    except SystemExit as error:
        print(error, file=sys.stderr)
        return 1
    return 0


class CliArgs(NamedTuple):
    image: str
    binaries: list[Path]


def parse_cli(argv: list[str] | None = None) -> CliArgs:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--image",
        default=DEFAULT_IMAGE,
        help=f"Container image to run the binary inside (default: {DEFAULT_IMAGE}).",
    )
    parser.add_argument("binaries", nargs="+", type=Path)
    raw = parser.parse_args(argv)
    return CliArgs(image=raw.image, binaries=raw.binaries)


def main(
    argv: list[str] | None = None,
    *,
    make_client: Callable[[], AsyncDockerClient] = _make_client,
) -> int:
    args = parse_cli(argv)
    return asyncio.run(_main_async(args.binaries, args.image, make_client=make_client))


if __name__ == "__main__":
    raise SystemExit(main())
