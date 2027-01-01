#!/usr/bin/env python3
"""Prove that Soldr can bootstrap and build on an Alpine musl host."""

# pyright: strict

from __future__ import annotations

import argparse
import asyncio
import shlex
import sys
from pathlib import Path
from typing import NamedTuple

_REPO_ROOT = Path(__file__).resolve().parents[1]
for _p in (_REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncDockerClient,
    AsyncDockerError,
    AsyncDockerErrorKind,
    AsyncDockerManifest,
    DockerEnvVar,
    DockerRunRequest,
    EnvFlagStyle,
    ImageRef,
    StdioMode,
    redact_plan_argv,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

_ALPINE_HOST_SCRIPT = r"""
set -eu
if command -v zig >/dev/null; then
  echo "unexpected zig on Alpine host" >&2
  exit 1
fi
for tool in cc gcc rustc cargo; do
  if command -v "$tool" >/dev/null; then
    echo "unexpected preinstalled $tool on Alpine host" >&2
    exit 1
  fi
done
apk add --no-cache gcc musl-dev
mkdir -p /tmp/alpine-soldr-host/src
cd /tmp/alpine-soldr-host
printf '%s\n' '[package]' 'name = "alpine-soldr-host"' 'version = "0.1.0"' 'edition = "2021"' > Cargo.toml
printf '%s\n' '[toolchain]' 'channel = "nightly-2026-11-13"' > rust-toolchain.toml
printf '%s\n' 'fn main() { println!("alpine musl host"); }' > src/main.rs
soldr toolchain ensure --json
soldr cargo build --target x86_64-unknown-linux-musl
test -x target/x86_64-unknown-linux-musl/debug/alpine-soldr-host
if find "${SOLDR_HOME}" -iname '*zig*' -print -quit | grep -q .; then
  echo "unexpected zig in Soldr state" >&2
  exit 1
fi
"""


def _container_request(image: str, github_token: str | None) -> DockerRunRequest:
    env_vars = (
        (DockerEnvVar("SOLDR_GITHUB_TOKEN", github_token, secret=True),)
        if github_token
        else ()
    )
    return DockerRunRequest(
        image=ImageRef(image),
        command=("sh", "-ec", _ALPINE_HOST_SCRIPT),
        remove=True,
        env_vars=env_vars,
        env_flag_style=EnvFlagStyle.LONG,
    )


def container_command(image: str, github_token: str | None) -> list[str]:
    """Build the Docker command without invoking it, for unit-test coverage."""
    return list(
        AsyncDockerManifest().render(_container_request(image, github_token)).argv
    )


async def _run_acceptance_async(
    image: str,
    github_token: str | None,
    timeout_seconds: int,
    *,
    client: AsyncDockerClient | None = None,
) -> int:
    docker = client or AsyncDockerClient()
    request = _container_request(image, github_token)
    plan = docker.manifest.render(request, deadline_secs=float(timeout_seconds))
    display_argv = redact_plan_argv(plan)
    print(f"$ {shlex.join(display_argv[:-1])} <script>", flush=True)
    try:
        result = await docker.run(
            request,
            deadline_secs=float(timeout_seconds),
            stdio_mode=StdioMode.INHERIT,
            check=False,
        )
        return result.returncode
    except AsyncDockerError as exc:
        if exc.kind is AsyncDockerErrorKind.TIMEOUT:
            print(
                f"Alpine musl host acceptance exceeded {timeout_seconds}s", flush=True
            )
            return 124
        print(str(exc), file=sys.stderr)
        return exc.returncode or 1


class _CliArgs(NamedTuple):
    image: str
    timeout_seconds: int


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _CliArgs:
    raw = parser.parse_args(argv)
    if not isinstance(raw.image, str) or not isinstance(raw.timeout_seconds, int):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(image=raw.image, timeout_seconds=raw.timeout_seconds)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--image", required=True)
    parser.add_argument("--timeout-seconds", type=int, default=600)
    args = _parse_cli_args(parser, argv)
    return asyncio.run(
        _run_acceptance_async(
            args.image,
            _env.get(EnvKey.SOLDR_GITHUB_TOKEN),
            args.timeout_seconds,
        )
    )


if __name__ == "__main__":
    raise SystemExit(main())
