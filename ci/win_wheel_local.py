#!/usr/bin/env python3
"""Build an installable win-x64 soldr wheel in Docker. Run it with no arguments.

    uv run --no-project python ci/win_wheel_local.py

Why this exists: a host whose soldr is wedged cannot build a replacement with
itself. This builds one on Linux, cross-compiled for Windows x64, driven by a
*released* soldr from PyPI, and leaves the wheel in `dist/win-wheel/` ready for
`uv pip install`.

Everything is baked in -- the Dockerfile is embedded below and the image is
built from stdin, so this one file is the whole harness. No context directory,
no second script, no long `docker run -v ... -v ...` line to retype.

Speed comes from two layers:

* **Bake time** -- the Rust toolchain, the Windows std, the blessed MSVC
  SDK/sysroot and maturin land in image layers, so a cold run downloads none of
  them. Measured at ~110s including the SDK.
* **Run time** -- `/root/.soldr` (which holds soldr's managed CARGO_HOME,
  RUSTUP_HOME, the SDK and the compiler cache) and `/work/target` are named
  volumes, so a warm rebuild compiles only what changed.

Dev profile on purpose: this is a recovery/test harness, so build time matters
more than binary size. `--release` is there for the rare case where the shipped
shape is what needs reproducing. Release wheels come from `auto-release.yml`.

Options, all optional::

    --release        build the release profile instead of dev
    --rebuild-image  bake the image from scratch (ignores the layer cache)
    --status         show the image and volumes, then exit
    --wipe           remove the warm volumes (the only destructive action)
"""

# pyright: strict

from __future__ import annotations

import argparse
import asyncio
import hashlib
import shlex
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import NamedTuple

_REPO_ROOT = Path(__file__).resolve().parents[1]
for _p in (_REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncDockerClient,
    AsyncDockerError,
    BindMount,
    ContainerPath,
    DockerBuildRequest,
    DockerEnvVar,
    DockerRunRequest,
    ImageRef,
    StdioMode,
    VolumeMount,
    VolumeName,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

# --- baked-in configuration -------------------------------------------------

REPO_ROOT = Path(__file__).resolve().parents[1]
OUT_DIR = REPO_ROOT / "dist" / "win-wheel"
IMAGE = "soldr-win-wheel"
TARGET = "x86_64-pc-windows-msvc"
RUST_TOOLCHAIN = "nightly-2026-11-13"

BUILD_COMMAND = "soldr maturin build --target {target} --out /out {profile}"

DOCKERFILE = f"""
FROM python:3.13-slim-bookworm

# clang/lld back the MSVC link path; git is needed for the vendored submodules
# and cargo's git dependencies.
RUN --mount=type=cache,target=/var/cache/apt,sharing=locked \\
    --mount=type=cache,target=/var/lib/apt/lists,sharing=locked \\
    apt-get -o Acquire::Retries=5 update \\
    && apt-get -o Acquire::Retries=5 install -y --no-install-recommends \\
        ca-certificates clang curl git lld llvm pkg-config xz-utils

COPY --from=ghcr.io/astral-sh/uv:0.9.18 /uv /uvx /usr/local/bin/

RUN --mount=type=cache,target=/root/.cache/uv \\
    uv pip install --system --break-system-packages soldr

# Bake the toolchain and the target lifecycle so a cold run downloads nothing.
# `--allow-unpinned` is required and honest here: there is no
# `rust-toolchain.toml` in the image, so soldr is told explicitly that
# resolving rustc from PATH is intended at bake time. At run time the repo is
# mounted and its pin applies again. soldr's own `prepare --help` calls out
# this docker-bake shape.
RUN soldr rustup toolchain install {RUST_TOOLCHAIN} --profile minimal --no-self-update \\
    && soldr rustup default {RUST_TOOLCHAIN} \\
    && soldr rustup target add {TARGET} --toolchain {RUST_TOOLCHAIN} \\
    && soldr prepare --target {TARGET} --allow-unpinned

WORKDIR /work
"""

# --- plumbing ---------------------------------------------------------------


@dataclass(frozen=True)
class VolumeNames:
    """The two named Docker volumes that carry a checkout's warm state."""

    soldr: str
    target: str

    def all(self) -> list[str]:
        return [self.soldr, self.target]


def volume_names() -> VolumeNames:
    """Per-checkout volume names, so sibling clones keep separate warm trees.

    Note neither is `~/.cargo` or `~/.rustup`: soldr keeps its managed
    CARGO_HOME and RUSTUP_HOME *inside* its own home, so one volume at
    `/root/.soldr` carries the registry, toolchain, SDK and compiler cache.
    """
    suffix = hashlib.sha256(str(REPO_ROOT).encode("utf-8")).hexdigest()[:10]
    return VolumeNames(f"{IMAGE}-soldr-{suffix}", f"{IMAGE}-target-{suffix}")


async def docker_available_async(client: AsyncDockerClient) -> bool:
    try:
        result = await client.version(
            server_version_only=True,
            deadline_secs=20.0,
            stdio_mode=StdioMode.INHERIT,
        )
    except AsyncDockerError:
        return False
    return result.returncode == 0


async def build_image_async(client: AsyncDockerClient, *, rebuild: bool) -> int:
    """Build from stdin so the harness needs no context directory."""
    request = DockerBuildRequest(
        tag=ImageRef(IMAGE),
        stdin_dockerfile=DOCKERFILE.encode("utf-8"),
        no_cache=rebuild,
    )
    print(f"+ {shlex.join(client.manifest.render(request).argv)}", flush=True)
    result = await client.build(
        request,
        deadline_secs=3600.0,
        stdio_mode=StdioMode.INHERIT,
        check=False,
    )
    return result.returncode


async def build_wheel_async(client: AsyncDockerClient, *, release: bool) -> int:
    volumes = volume_names()
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    for name in volumes.all():
        await client.volume_create(
            VolumeName(name), stdio_mode=StdioMode.INHERIT, check=False
        )

    profile = "--release" if release else ""
    inner = BUILD_COMMAND.format(target=TARGET, profile=profile).strip()
    request = DockerRunRequest(
        image=ImageRef(IMAGE),
        command=("bash", "-lc", inner),
        remove=True,
        bind_mounts=(
            BindMount(source=str(REPO_ROOT), target=ContainerPath("/work")),
            BindMount(source=str(OUT_DIR), target=ContainerPath("/out")),
        ),
        volume_mounts=(
            VolumeMount(VolumeName(volumes.target), ContainerPath("/work/target")),
            VolumeMount(VolumeName(volumes.soldr), ContainerPath("/root/.soldr")),
        ),
        env_vars=(
            DockerEnvVar("CARGO_BUILD_JOBS", _env.get(EnvKey.CARGO_BUILD_JOBS, "2")),
            DockerEnvVar("SOLDR_JOBS", _env.get(EnvKey.SOLDR_JOBS, "2")),
        ),
        workdir=ContainerPath("/work"),
    )
    print(f"+ {shlex.join(client.manifest.render(request).argv)}", flush=True)
    result = await client.run(
        request,
        deadline_secs=7200.0,
        stdio_mode=StdioMode.INHERIT,
        check=False,
    )
    return result.returncode


class _CliArgs(NamedTuple):
    release: bool
    rebuild_image: bool
    status: bool
    wipe: bool


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _CliArgs:
    raw = parser.parse_args(argv)
    if (
        not isinstance(raw.release, bool)
        or not isinstance(raw.rebuild_image, bool)
        or not isinstance(raw.status, bool)
        or not isinstance(raw.wipe, bool)
    ):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(
        release=raw.release,
        rebuild_image=raw.rebuild_image,
        status=raw.status,
        wipe=raw.wipe,
    )


async def _main_async(
    args: _CliArgs, *, client: AsyncDockerClient | None = None
) -> int:
    docker = client or AsyncDockerClient()
    if not await docker_available_async(docker):
        print(
            "win_wheel_local: docker is not available. Start Docker Desktop (or the "
            "daemon) and retry.",
            file=sys.stderr,
        )
        return 2

    if args.status:
        await docker.image_list(ImageRef(IMAGE), stdio_mode=StdioMode.INHERIT)
        await docker.volume_list(name_filter=f"{IMAGE}-", stdio_mode=StdioMode.INHERIT)
        return 0

    if args.wipe:
        res = await docker.volume_remove(
            tuple(VolumeName(v) for v in volume_names().all()),
            force=True,
            stdio_mode=StdioMode.INHERIT,
            check=False,
        )
        return res.returncode

    before: set[str] = (
        {path.name for path in OUT_DIR.glob("*.whl")} if OUT_DIR.is_dir() else set()
    )

    code = await build_image_async(docker, rebuild=args.rebuild_image)
    if code != 0:
        return code
    code = await build_wheel_async(docker, release=args.release)
    if code != 0:
        return code

    produced = sorted(path for path in OUT_DIR.glob("*.whl") if path.name not in before)
    if not produced:
        print(
            f"win_wheel_local: build succeeded but no new wheel appeared in {OUT_DIR}",
            file=sys.stderr,
        )
        return 1

    print()
    for wheel in produced:
        print(f"win_wheel_local: {wheel} ({wheel.stat().st_size} bytes)")
    print("\ninstall it with:")
    print(f'  uv pip install --python <interpreter> "{produced[0]}"')
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--release", action="store_true")
    parser.add_argument("--rebuild-image", action="store_true")
    parser.add_argument("--status", action="store_true")
    parser.add_argument("--wipe", action="store_true")
    args = _parse_cli_args(parser, argv)
    return asyncio.run(_main_async(args))


if __name__ == "__main__":
    sys.exit(main())
