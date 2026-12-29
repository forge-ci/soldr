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
import shlex
import subprocess
import sys
from collections.abc import Mapping, Sequence
from pathlib import Path
from types import MappingProxyType

_BOOT_ROOT = Path(__file__).resolve().parents[2]
for _p in (_BOOT_ROOT / "src", _BOOT_ROOT / "ci", Path(__file__).resolve().parent):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
import release_plan  # noqa: E402  # pylint: disable=wrong-import-position
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    GitMutationClient,
    GitOptions,
    OptionalLocks,
    RepoRelPath,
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


def cargo_command(driver: Path, *args: str) -> list[str]:
    """Return a Cargo command routed through pinned Soldr and rustup."""

    return [str(driver), "rustup", "run", TOOLCHAIN, "cargo", *args]


def run(command: Sequence[str], *, env: Mapping[str, str] | None = None) -> None:
    print(f"release helper: $ {shlex.join(command)}", flush=True)
    subprocess.run(command, check=True, env=_env.child_env(env))


def release_build_environment(
    base: Mapping[str, str], *, target: str
) -> MappingProxyType[str, str]:
    values: dict[EnvKey, str] = {
        EnvKey.SOLDR_RELEASE_CI: "1",
        EnvKey.CARGO_BUILD_JOBS: "2",
        EnvKey.SOLDR_JOBS: "2",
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
    env = _env.child_env(base, values=values, remove=(EnvKey.RUSTC_WRAPPER,))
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


def build_binary(driver: Path, target: str) -> None:
    env = release_build_environment(_env.snapshot(), target=target)
    clean = cargo_command(
        driver, "clean", "-p", "soldr-cli", "--target", target, "--release"
    )
    print(f"release helper: $ {shlex.join(clean)}", flush=True)
    subprocess.run(
        clean,
        check=False,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        env=_env.child_env(env),
    )
    run(
        cargo_command(
            driver,
            "build",
            "--release",
            "--locked",
            "--target",
            target,
            "--package",
            "soldr-cli",
            "--features",
            "tokio-console",
            "--bin",
            "soldr",
        ),
        env=_env.child_env(env),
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


def restore_version_manifests() -> None:
    """Undo any manifest edits a previous step left behind.

    Best-effort exactly as the inline `|| true` was: on a fresh checkout
    there is nothing to restore and git exits non-zero, which is not a
    failure of this step.
    """
    GitMutationClient(
        Path.cwd(), GitOptions(locks=OptionalLocks.GIT_DEFAULT)
    ).restore_paths(
        (
            RepoRelPath("Cargo.toml"),
            RepoRelPath("Cargo.lock"),
            RepoRelPath("crates/soldr-cli/Cargo.toml"),
        ),
        check=False,
    )


def build_matrix_binary(driver: Path, target: str) -> None:
    """Build the release binary for a matrix target through `soldr build`.

    Distinct from `build_binary` on purpose. That one drives
    `soldr rustup run <toolchain> cargo build --locked` and serves the one
    remaining native lane (ARM64 musl, whose catalogue compiler is
    i386-hosted and cannot execute on the native ARM64 runner it builds on)
    that must bypass target preparation. This one drives soldr's blessed
    `soldr build` surface, does *not* pass `--locked`, and runs
    `soldr prepare` for GNU Linux. Those differences are load-bearing for the
    targets this lane covers, so the two paths are extracted separately
    rather than merged -- unifying them would silently change what every
    release binary is built with. Whether they *should* converge is a
    question for soldr#2469 Phase 3, with the candidate workflow available to
    prove it.

    soldr#3071: both `apple-darwin` targets moved into this lane (Linux
    cross, same as Windows) when native macOS runners were removed from CI.
    Neither macOS SDK access nor Xcode CLT is available or needed here; the
    blessed build's bundled LLVM plus managed macOS SDK produce the binary
    entirely on the ubuntu-24.04 runner this lane already uses for every
    other target.

    The profile environment (`CARGO_PROFILE_RELEASE_*`, job bounds) stays in
    the workflow: those values are matrix expressions -- MSVC takes
    `lto=false`/`codegen-units=16` and everything else `thin`/`1` -- and
    moving them here would mean reimplementing the matrix in Python. The one
    exception is `CARGO_PROFILE_RELEASE_SPLIT_DEBUGINFO`, which only
    `apple-darwin` needs (soldr#3038 -- see `release_build_environment`'s
    docstring for why "packed" is macOS-native rather than a duplicate of the
    Linux post-link carve-out) and stays here rather than in the shared
    per-matrix-row `env:` block, which every non-darwin row would otherwise
    also have to spell out as a no-op.
    """
    restore_version_manifests()

    clean = [str(driver), "cargo", "clean", "-p", "soldr-cli", "--target", target]
    clean += ["--release"]
    print(f"release helper: $ {shlex.join(clean)}", flush=True)
    subprocess.run(
        clean, check=False, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
    )

    env = _env.snapshot()
    concurrency = release_plan.compute_build_concurrency(
        release_plan.BuildConcurrencyInput(forge_ci=_env.flag(EnvKey.FORGE_CI, env))
    )
    release_plan.apply_build_concurrency(env, concurrency)
    if _is_darwin_target(target):
        env["CARGO_PROFILE_RELEASE_SPLIT_DEBUGINFO"] = "packed"

    # `--no-cache` avoids the resident embedded daemon behind the old
    # Linux-hosted cross-build memory collision.
    run(
        [
            str(driver),
            "--no-cache",
            "build",
            "--release",
            "--target",
            target,
            "--package",
            "soldr-cli",
            "--features",
            "tokio-console",
            "--bin",
            "soldr",
        ],
        env=_env.child_env(env),
    )

    if _is_linux_gnu_target(target):
        github_env = _env.get(EnvKey.GITHUB_ENV)
        if github_env:
            run(
                [str(driver), "prepare", "--target", target, "--github-env", github_env]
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


def build_dev_binary(driver: Path, target: str) -> None:
    """Build the dev-channel `soldr` exactly like main CI's host driver.

    Dev binaries run only on the NixOS Dells and are optimised for build
    time: no `--no-cache`, none of the public release's portability settings.
    Like that CI step this unsets the global job caps setup-soldr may export
    and builds into the workspace `target/`; the binary lands in
    `target/<target>/debug/`.
    """
    restore_version_manifests()
    env = _env.snapshot()
    for key in ("CARGO_BUILD_JOBS", "SOLDR_JOBS", "SOLDR_RELEASE_CI"):
        env.pop(key, None)
    env["CARGO_TARGET_DIR"] = str(Path.cwd() / "target")
    run(
        [str(driver), *HOST_CI_DRIVER_BUILD, "--bin", "soldr", "--target", target],
        env=_env.child_env(env),
    )
    github_env = _env.get(EnvKey.GITHUB_ENV)
    if _is_linux_gnu_target(target) and github_env:
        run([str(driver), "prepare", "--target", target, "--github-env", github_env])


def main(argv: Sequence[str] | None = None) -> int:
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
    if args.command == "matrix-binary":
        if args.dev:
            build_dev_binary(driver, args.target)
        else:
            build_matrix_binary(driver, args.target)
    else:
        build_binary(driver, args.target)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
