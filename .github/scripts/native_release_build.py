#!/usr/bin/env python3
"""Run release builds that must use a native host toolchain.

The pinned Soldr remains the Rust front door, but ``soldr rustup run ...
cargo`` deliberately avoids repeating blessed target preparation. This is
required for native ARM64 musl (whose catalogue compiler is i386-hosted and
cannot execute on the native ARM64 runner it builds on).

soldr#3071: macOS release binaries (both `apple-darwin` triples) no longer
use this native path -- no GitHub Actions job may run on a macos-* runner, so
they cross-build through `build_matrix_binary` on the same ubuntu-24.04
runner as Windows, via soldr's blessed `soldr build` surface.
"""

# pyright: strict

from __future__ import annotations

import argparse
import asyncio
import sys
from collections.abc import Mapping, Sequence
from enum import Enum
from pathlib import Path
from types import MappingProxyType
from typing import NamedTuple, Protocol

_BOOT_ROOT = Path(__file__).resolve().parents[2]
for _p in (_BOOT_ROOT / "src", _BOOT_ROOT / "ci", Path(__file__).resolve().parent):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]
import release_plan  # noqa: E402  # pylint: disable=wrong-import-position
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncCommandTransport,
    AsyncGitMutationClient,
    AsyncGitOptions,
    AsyncSoldrClient,
    AsyncSoldrManifest,
    AsyncSoldrOptions,
    OptionalLocks,
    RepoRelPath,
    SoldrBuildRequest,
    SoldrCargoBuild,
    SoldrCargoClean,
    SoldrPrepareRequest,
    SoldrRustupRunCargoRequest,
    StdioMode,
    parse_soldr_build_options,
    read_rust_toolchain_channel,
    try_parse_target_triple,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

TOOLCHAIN = read_rust_toolchain_channel()


def _is_darwin_target(target: str) -> bool:
    parsed = try_parse_target_triple(target)
    return parsed.is_darwin if parsed is not None else target.endswith("-apple-darwin")


def _is_linux_gnu_target(target: str) -> bool:
    parsed = try_parse_target_triple(target)
    return (
        parsed.is_linux_gnu
        if parsed is not None
        else target.endswith("-unknown-linux-gnu")
    )


class _CargoVerb(Enum):
    CLEAN = "clean"
    BUILD = "build"


# stringly: edge
def _parse_cargo_verb(raw: str) -> _CargoVerb:
    for member in _CargoVerb:
        if member.value == raw:
            return member
    raise ValueError(f"unsupported cargo subcommand: {raw!r}")


def cargo_command(driver: Path, *args: str) -> list[str]:
    """Return a Cargo command routed through pinned Soldr and rustup."""
    if not args:
        raise ValueError("cargo_command requires a cargo subcommand")
    verb = _parse_cargo_verb(args[0])
    manifest = AsyncSoldrManifest(AsyncSoldrOptions(program=str(driver)))
    if verb is _CargoVerb.CLEAN:
        pkgs: list[str] = []
        target: str | None = None
        release = False
        idx = 1
        while idx < len(args):
            if args[idx] in ("-p", "--package") and idx + 1 < len(args):
                pkgs.append(args[idx + 1])
                idx += 2
            elif args[idx] == "--target" and idx + 1 < len(args):
                target = args[idx + 1]
                idx += 2
            elif args[idx] == "--release":
                release = True
                idx += 1
            else:
                raise ValueError(f"unsupported clean flag: {args[idx]!r}")
        return list(
            manifest.render(
                SoldrRustupRunCargoRequest(
                    TOOLCHAIN,
                    SoldrCargoClean(
                        packages=tuple(pkgs), target=target, release=release
                    ),
                )
            ).argv
        )
    opts = parse_soldr_build_options(args[1:])
    return list(
        manifest.render(
            SoldrRustupRunCargoRequest(TOOLCHAIN, SoldrCargoBuild(extra_options=opts))
        ).argv
    )


def release_build_environment(
    base: Mapping[str, str], *, target: str
) -> MappingProxyType[str, str]:
    values: dict[EnvKey, str] = {
        EnvKey.SOLDR_RELEASE_CI: "1",
    }
    if _is_darwin_target(target):
        # soldr#3038: [profile.release] defaults `split-debuginfo` to "off"
        # -- a post-link objcopy carve-out (stage_release_binaries.py::
        # stage_debug_symbols) replaced rustc's packed split on Linux,
        # because "packed" only sees the DWARF rustc itself compiles for
        # this build and left the precompiled std's and every `cc`-built C
        # dependency's DWARF embedded in the shipped binary AND duplicated
        # into the `.dwp`. macOS does not have that duplication problem:
        # `dsymutil` gathers debug info from the intermediate `.o` files via
        # N_OSO stabs, not from what ends up embedded in the linked binary,
        # so "packed" (which runs dsymutil) stays the native answer here.
        # See docs/DEBUG_SIDECARS.md.
        values[EnvKey.CARGO_PROFILE_RELEASE_SPLIT_DEBUGINFO] = "packed"
    env = _env.child_env(
        base,
        values=values,
        remove=(EnvKey.RUSTC_WRAPPER, EnvKey.CARGO_BUILD_JOBS, EnvKey.SOLDR_JOBS),
    )
    # soldr#786 linux+macOS follow-up: debug info generation is
    # controlled by `[profile.release] debug` in the workspace
    # Cargo.toml (`line-tables-only`). This used to force it back off
    # with CARGO_PROFILE_RELEASE_DEBUG=0 -- a profile env var
    # outranks the Cargo.toml setting, so that override would have
    # silently made the Cargo.toml change a no-op for the native
    # ARM64-musl and macOS release binaries built through this path.
    env["CARGO_PROFILE_RELEASE_LTO"] = "thin"
    env["CARGO_PROFILE_RELEASE_CODEGEN_UNITS"] = "1"
    return MappingProxyType(env)


def build_binary(
    driver: Path,
    target: str,
    *,
    transport: AsyncCommandTransport | None = None,
) -> None:
    env = release_build_environment(_env.snapshot(), target=target)
    client = AsyncSoldrClient(
        AsyncSoldrOptions(program=str(driver)), transport=transport
    )
    child_env = _env.child_env(env)
    asyncio.run(
        client.rustup_run_cargo(
            TOOLCHAIN,
            SoldrCargoClean(packages=("soldr-cli",), target=target, release=True),
            env=child_env,
            stdio_mode=StdioMode.CAPTURE,
            check=False,
        )
    )
    asyncio.run(
        client.rustup_run_cargo(
            TOOLCHAIN,
            SoldrCargoBuild(
                release=True,
                locked=True,
                target=target,
                packages=("soldr-cli",),
                features=("tokio-console",),
                bins=("soldr",),
            ),
            env=child_env,
            stdio_mode=StdioMode.INHERIT,
            check=True,
        )
    )
    output = Path("target") / target / "release"
    if not (output / "soldr").is_file():
        raise RuntimeError(f"release binary was not produced under {output}")
    print(f"release helper: produced {output / 'soldr'}", flush=True)


# stringly: edge
def _is_windows_runner() -> bool:
    return _env.get(EnvKey.RUNNER_OS) == "Windows"


def matrix_driver() -> Path:
    """The just-built release driver, by runner OS."""
    suffix = ".exe" if _is_windows_runner() else ""
    return Path("target") / "release" / f"soldr{suffix}"


class RestorePaths(Protocol):
    """`git restore` of `paths` in the checkout; `check` as `restore_paths` takes it."""

    async def __call__(
        self, paths: tuple[RepoRelPath, ...], /, *, check: bool
    ) -> None: ...


async def _restore_in_checkout(paths: tuple[RepoRelPath, ...], *, check: bool) -> None:
    await AsyncGitMutationClient(
        Path.cwd(), AsyncGitOptions(locks=OptionalLocks.GIT_DEFAULT)
    ).restore_paths(paths, check=check)


async def restore_version_manifests(
    restore: RestorePaths = _restore_in_checkout,
) -> None:
    """Undo any manifest edits a previous step left behind.

    Best-effort exactly as the inline `|| true` was: on a fresh checkout
    there is nothing to restore and git exits non-zero, which is not a
    failure of this step.
    """
    await restore(
        (
            RepoRelPath("Cargo.toml"),
            RepoRelPath("Cargo.lock"),
            RepoRelPath("crates/soldr-cli/Cargo.toml"),
        ),
        check=False,
    )


async def build_matrix_binary(
    driver: Path,
    target: str,
    *,
    transport: AsyncCommandTransport | None = None,
    restore: RestorePaths = _restore_in_checkout,
) -> None:
    """Build the release binary for a matrix target through `soldr build`."""
    await restore_version_manifests(restore)
    client = AsyncSoldrClient(
        AsyncSoldrOptions(program=str(driver)), transport=transport
    )
    (
        await client.cargo(
            SoldrCargoClean(packages=("soldr-cli",), target=target, release=True),
            stdio_mode=StdioMode.CAPTURE,
            check=False,
        )
    )

    env = _env.snapshot()
    concurrency = release_plan.compute_build_concurrency(
        release_plan.BuildConcurrencyInput(forge_ci=_env.flag(EnvKey.FORGE_CI, env))
    )
    release_plan.apply_build_concurrency(env, concurrency)
    if _is_darwin_target(target):
        env["CARGO_PROFILE_RELEASE_SPLIT_DEBUGINFO"] = "packed"

    (
        await client.build(
            SoldrBuildRequest(
                release=True,
                target=target,
                packages=("soldr-cli",),
                features=("tokio-console",),
                bin_name="soldr",
            ),
            env=_env.child_env(env),
            stdio_mode=StdioMode.INHERIT,
            check=True,
        )
    )

    if _is_linux_gnu_target(target):
        github_env = _env.get(EnvKey.GITHUB_ENV)
        if github_env:
            (
                await client.prepare(
                    SoldrPrepareRequest(target=target, github_env=Path(github_env)),
                    stdio_mode=StdioMode.INHERIT,
                    check=True,
                )
            )

    output = Path("target") / target / "release"
    print(f"=== post-build diagnostic: {output}/ ===", flush=True)
    if output.is_dir():
        for entry in sorted(output.iterdir())[:20]:
            print(f"  {entry.name}", flush=True)
    else:
        print(f"  (missing: {output})", flush=True)
    print("===================================================", flush=True)


# The exact command main CI's Linux x64 lane runs in "Build ci-test driver"
# (.github/workflows/_build-and-test.yml). The dev build shares that lane's
# warm compile cache only while every rustc argument matches it, so this must
# stay identical to that step (tests/test_native_release_build.py checks).
HOST_CI_DRIVER_BUILD = ("cargo", "build", "--profile", "dev", "-p", "soldr-cli")


async def build_dev_binary(
    driver: Path,
    target: str,
    *,
    transport: AsyncCommandTransport | None = None,
    restore: RestorePaths = _restore_in_checkout,
) -> None:
    """Build the dev-channel `soldr` exactly like main CI's host driver.

    Dev binaries run only on the NixOS Dells and are optimised for build
    time without the public release's portability settings.
    Like that CI step this unsets the global job caps setup-soldr may export
    and builds into the workspace `target/`; the binary lands in
    `target/<target>/debug/`.
    """
    await restore_version_manifests(restore)
    env = _env.snapshot()
    for key in ("CARGO_BUILD_JOBS", "SOLDR_JOBS", "SOLDR_RELEASE_CI"):
        env.pop(key, None)
    env["CARGO_TARGET_DIR"] = str(Path.cwd() / "target")
    client = AsyncSoldrClient(
        AsyncSoldrOptions(program=str(driver)), transport=transport
    )
    (
        await client.cargo(
            SoldrCargoBuild(
                profile="dev",
                packages=("soldr-cli",),
                bins=("soldr",),
                target=target,
            ),
            env=_env.child_env(env),
            stdio_mode=StdioMode.INHERIT,
            check=True,
        )
    )
    github_env = _env.get(EnvKey.GITHUB_ENV)
    if _is_linux_gnu_target(target) and github_env:
        (
            await client.prepare(
                SoldrPrepareRequest(target=target, github_env=Path(github_env)),
                stdio_mode=StdioMode.INHERIT,
                check=True,
            )
        )


class BinaryArgs(NamedTuple):
    driver: Path
    target: str
    matrix: bool
    dev: bool


def parse_cli(argv: Sequence[str] | None) -> BinaryArgs:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)

    binary = subparsers.add_parser("binary")
    binary.add_argument("--driver", type=Path, required=True)
    binary.add_argument("--target", required=True)

    matrix_binary = subparsers.add_parser("matrix-binary")
    matrix_binary.add_argument("--target", required=True)
    matrix_binary.add_argument(
        "--dev",
        action="store_true",
        help="dev channel: main CI's host driver build, through the shared cache",
    )

    args = parser.parse_args(argv)
    # `matrix-binary` derives its driver from RUNNER_OS rather than taking one:
    # the workflow previously spelled that `case "$RUNNER_OS" in Windows) ...`
    # at every call site, which is exactly the kind of duplication this
    # extraction exists to remove.
    driver = (
        matrix_driver() if args.command == "matrix-binary" else args.driver
    ).resolve()
    if not driver.is_file():
        parser.error(f"pinned Soldr driver does not exist: {driver}")
    matrix = args.command == "matrix-binary"
    return BinaryArgs(driver, args.target, matrix, matrix and args.dev)


def main(argv: Sequence[str] | None = None) -> int:
    args = parse_cli(argv)
    driver = args.driver
    if args.matrix:
        if args.dev:
            asyncio.run(build_dev_binary(driver, args.target))
        else:
            asyncio.run(build_matrix_binary(driver, args.target))
    else:
        build_binary(driver, args.target)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
