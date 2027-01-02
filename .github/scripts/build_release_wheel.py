#!/usr/bin/env python3
"""Build one release wheel with Soldr's source-built Maturin downstream.

setup-soldr prepares the compiler, linker, SDK, and sysroot and advertises a
generic ``python -m build --wheel`` hook. We validate that contract, then
source-build the pinned ``soldr-maturin`` sdist and invoke its ``maturin``
executable directly. This bootstraps the downstream even while the release
driver is an older Soldr that predates the managed-package integration.
"""

# pyright: strict

from __future__ import annotations

import argparse
import asyncio
import json
import os
import shlex
import shutil
import subprocess
import sys
from collections.abc import Callable, Mapping, Sequence
from pathlib import Path
from types import MappingProxyType
from typing import NamedTuple, Protocol, cast

# Use regular-file capture without an installed Python dependency.
_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (Path(__file__).resolve().parent, _REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
# pylint: disable-next=wrong-import-position,wrong-import-order
from _ci_domain import is_windows_host  # noqa: E402
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncCommandTransport,
    AsyncMaturinClient,
    AsyncMaturinManifest,
    AsyncMaturinOptions,
    AsyncReleaseProbeClient,
    AsyncReleaseProbeOptions,
    AsyncSoldrClient,
    AsyncSoldrOptions,
    AsyncUvClient,
    AsyncUvManifest,
    MaturinBuildRequest,
    PackageNameSpec,
    PythonSpec,
    RequirementSpec,
    StdioMode,
    TargetTriple,
    UvPipInstallRequest,
    UvVenvRequest,
    load_release_included_triples,
    parse_maturin_compatibility,
    read_rust_toolchain_channel,
    try_parse_target_triple,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

RELEASE_TARGET_TRIPLES: frozenset[TargetTriple] = frozenset(
    load_release_included_triples()
)
RELEASE_TARGETS: frozenset[str] = frozenset(t.as_str() for t in RELEASE_TARGET_TRIPLES)
CONTRACT_PATH = (
    Path(__file__).resolve().parents[2] / "contracts" / "zccache-runtime.v1.json"
)
_CONTRACT_DOC = cast(
    dict[str, object], json.loads(CONTRACT_PATH.read_text(encoding="utf-8"))
)
MATURIN_CONTRACT = cast(dict[str, object], _CONTRACT_DOC["maturin"])
SOLDR_MATURIN_PACKAGE = str(MATURIN_CONTRACT["pypi_package"])
SOLDR_MATURIN_VERSION = str(MATURIN_CONTRACT["managed_version"])
SOLDR_MATURIN_REQUIREMENT = f"{SOLDR_MATURIN_PACKAGE}=={SOLDR_MATURIN_VERSION}"
SOLDR_TOOLCHAIN = read_rust_toolchain_channel()
SOLDR_MATURIN_VENV = Path("target/soldr-maturin-release-env")
SOLDR_TOOLCHAIN_SHIMS = Path("target/soldr-maturin-release-shims")


def validate_target(target: str) -> TargetTriple:
    """Reject targets outside the canonical release matrix."""

    parsed = try_parse_target_triple(target)
    if parsed is None or parsed not in RELEASE_TARGET_TRIPLES:
        raise ValueError(f"unsupported release wheel target: {target}")
    return parsed


_RELEASE_PROFILE = "release"


def build_environment(
    target: str, base: Mapping[str, str]
) -> MappingProxyType[str, str]:
    """Copy *base* and enforce the release PEP 517 environment."""

    parsed = validate_target(target)
    env = _env.child_env(base)
    configured_profile = (env.get_key(EnvKey.SOLDR_PEP517_PROFILE) or "").strip()
    if configured_profile and configured_profile != _RELEASE_PROFILE:
        raise ValueError(
            f"release wheel requires SOLDR_PEP517_PROFILE=release, got {configured_profile!r}"
        )
    env.set_key(EnvKey.SOLDR_PEP517_PROFILE, "release")
    env.set_key(EnvKey.SOLDR_RELEASE_CI, "1")
    if parsed.is_windows_msvc:
        env.set_key(EnvKey.MATURIN_USE_XWIN, "0")
        # The pinned setup-soldr re-exports `soldr env`'s blanket
        # `CARGO_TARGET_<T>_LINKER=clang` placeholder after `soldr prepare`
        # already exported the correct `lld-link`, and the later GITHUB_ENV
        # write wins. rustc then invokes `clang -flavor link <MSVC args>`,
        # which clang rejects (`unknown argument: '-flavor'`). Pin the
        # linker back to lld-link — it matches the exported
        # `-C linker-flavor=lld-link` RUSTFLAGS and resolves from the
        # managed LLVM bin dir `soldr prepare` put on PATH.
        triple_env = target.upper().replace("-", "_")
        env[f"CARGO_TARGET_{triple_env}_LINKER"] = "lld-link"
    return MappingProxyType(env)


def _soldr_maturin_install_request(python: Path) -> UvPipInstallRequest:
    return UvPipInstallRequest(
        python=python,
        requirements=(
            RequirementSpec(SOLDR_MATURIN_REQUIREMENT),
            RequirementSpec("patchelf; platform_system == 'Linux'"),
        ),
        no_cache=True,
        no_binary=(PackageNameSpec(SOLDR_MATURIN_PACKAGE),),
    )


def soldr_maturin_install_command(python: Path) -> list[str]:
    """Install the pinned downstream from its sdist without build caching."""
    return list(AsyncUvManifest().render(_soldr_maturin_install_request(python)).argv)


def compatibility_for_target(target: str) -> str:
    """Return Maturin's release-wheel compatibility policy for *target*."""

    parsed = validate_target(target)
    if parsed.is_linux_gnu:
        return "manylinux_2_17"
    if parsed.is_linux_musl:
        return "musllinux_1_2"
    return "pypi"


def _maturin_build_request(target: str) -> MaturinBuildRequest:
    return MaturinBuildRequest(
        target=target,
        target_dir=Path("target"),
        out_dir=Path("dist"),
        compatibility=parse_maturin_compatibility(compatibility_for_target(target)),
        release=True,
        locked=True,
        strip=True,
    )


def maturin_build_command(maturin: Path, target: str) -> list[str]:
    """Return the locked direct build command for the release target."""
    manifest = AsyncMaturinManifest(AsyncMaturinOptions(program=str(maturin)))
    return list(manifest.render(_maturin_build_request(target)).argv)


def venv_executable(venv: Path, name: str) -> Path:
    """Return an executable path inside a platform-native virtualenv."""

    scripts = "Scripts" if is_windows_host() else "bin"
    suffix = ".exe" if is_windows_host() else ""
    return venv / scripts / f"{name}{suffix}"


def resolve_soldr_driver(env: Mapping[str, str]) -> Path:
    """Resolve the pinned host Soldr that owns source-build toolchain shims."""

    configured = env.get("SOLDR_RELEASE_DRIVER", "").strip()
    candidate = configured or shutil.which("soldr", path=env.get("PATH"))
    if not candidate:
        raise RuntimeError("could not resolve the pinned Soldr release driver")
    return Path(candidate)


def source_build_environment(
    base: Mapping[str, str],
) -> MappingProxyType[str, str]:
    """Strip cross-target state before compiling the host Maturin executable."""

    env = _env.child_env(
        base,
        remove=(
            EnvKey.AR,
            EnvKey.CARGO_BUILD_TARGET,
            EnvKey.CARGO_ENCODED_RUSTFLAGS,
            EnvKey.CC,
            EnvKey.CFLAGS,
            EnvKey.CXX,
            EnvKey.CXXFLAGS,
            EnvKey.MATURIN_USE_XWIN,
            EnvKey.PYO3_CROSS,
            EnvKey.PYO3_CROSS_LIB_DIR,
            EnvKey.PYO3_CROSS_PYTHON_VERSION,
            EnvKey.RANLIB,
            EnvKey.RUSTC,
            EnvKey.RUSTC_WRAPPER,
            EnvKey.RUSTFLAGS,
        ),
    )
    unregistered_exact = {
        "LDFLAGS",
        "PYO3_CONFIG_FILE",
        "_PYTHON_SYSCONFIGDATA_NAME",
    }
    for key in list(env):
        if key in unregistered_exact or key.startswith(
            ("AR_", "CC_", "CXX_", "RANLIB_")
        ):
            env.pop(key, None)
        elif key.startswith("CARGO_TARGET_"):
            env.pop(key, None)
    env.set_key(EnvKey.RUSTUP_TOOLCHAIN, SOLDR_TOOLCHAIN)
    return MappingProxyType(env)


async def resolve_toolchain_rustc_async(
    driver: Path,
    env: Mapping[str, str],
    *,
    transport: AsyncCommandTransport | None = None,
) -> Path:
    """Resolve rustc through the pinned Soldr without exposing its shim to probes."""
    soldr = AsyncSoldrClient(
        AsyncSoldrOptions(program=str(driver)), transport=transport
    )
    rustc = await soldr.rustup_which("rustc", env=_env.child_env(env))
    if not rustc.is_file():
        raise RuntimeError(f"Soldr resolved a missing rustc: {rustc}")
    return rustc


def resolve_toolchain_rustc(driver: Path, env: Mapping[str, str]) -> Path:
    """Resolve rustc through the pinned Soldr without exposing its shim to probes."""
    return asyncio.run(resolve_toolchain_rustc_async(driver, env))


class ResolveRustc(Protocol):
    """`resolve_toolchain_rustc_async`: the pinned rustc, looked up through `driver`."""

    async def __call__(
        self,
        driver: Path,
        env: Mapping[str, str],
        /,
        *,
        transport: AsyncCommandTransport | None = None,
    ) -> Path: ...


class HookDeps(NamedTuple):
    """The two lookups `run_hook` makes before the wheel build; defaults are real."""

    soldr_driver: Callable[[Mapping[str, str]], Path] = resolve_soldr_driver
    toolchain_rustc: ResolveRustc = resolve_toolchain_rustc_async


def with_toolchain_shims(
    base: Mapping[str, str], shim_dir: Path, rustc: Path
) -> MappingProxyType[str, str]:
    """Route Cargo through Soldr while exposing its pinned real rustc to probes."""

    shim_dir = shim_dir.resolve()
    rustc = rustc.resolve()
    suffix = ".exe" if is_windows_host() else ""
    env = _env.child_env(
        base,
        values={
            EnvKey.PATH: (
                f"{rustc.parent}{os.pathsep}{shim_dir}{os.pathsep}"
                f"{base.get(EnvKey.PATH.value, '')}"
            ),
            EnvKey.CARGO: str(shim_dir / f"cargo{suffix}"),
            EnvKey.RUSTC: str(rustc),
        },
    )
    return MappingProxyType(env)


def run(command: Sequence[str], *, env: Mapping[str, str]) -> None:
    """Run one visible release helper command."""

    print(f"release wheel helper: $ {shlex.join(command)}", flush=True)
    subprocess.run(command, check=True, env=_env.child_env(env))


def read_github_env(path: Path) -> MappingProxyType[str, str]:
    """Read the simple ``NAME=value`` records emitted by ``soldr prepare``."""

    result: dict[str, str] = {}
    for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        if not line:
            continue
        key, separator, value = line.partition("=")
        if not separator or not key:
            raise ValueError(f"invalid GitHub environment record at {path}:{number}")
        result[key] = value
    return MappingProxyType(result)


async def run_hook(
    *,
    target: str,
    hook: str,
    base_env: Mapping[str, str],
    probe_transport: AsyncCommandTransport | None = None,
    soldr_transport: AsyncCommandTransport | None = None,
    uv_transport: AsyncCommandTransport | None = None,
    maturin_transport: AsyncCommandTransport | None = None,
    deps: HookDeps | None = None,
) -> None:
    deps = HookDeps() if deps is None else deps
    command = shlex.split(hook)
    if command != ["python", "-m", "build", "--wheel"]:
        raise ValueError(f"unexpected setup-soldr target wheel hook: {hook!r}")
    target_env = build_environment(target, base_env)
    driver = deps.soldr_driver(target_env)
    host_env = source_build_environment(target_env)
    soldr = AsyncSoldrClient(
        AsyncSoldrOptions(program=str(driver)), transport=soldr_transport
    )
    await soldr.toolchain_link(
        SOLDR_TOOLCHAIN_SHIMS,
        force=True,
        env=_env.child_env(host_env),
        stdio_mode=StdioMode.INHERIT,
    )
    rustc = await deps.toolchain_rustc(driver, host_env, transport=soldr_transport)
    host_env = with_toolchain_shims(host_env, SOLDR_TOOLCHAIN_SHIMS, rustc)
    uv = AsyncUvClient(transport=uv_transport)
    await uv.venv(
        UvVenvRequest(
            venv_dir=SOLDR_MATURIN_VENV,
            python=PythonSpec(sys.executable),
            clear=True,
        ),
        env=_env.child_env(host_env),
        stdio_mode=StdioMode.INHERIT,
    )
    python = venv_executable(SOLDR_MATURIN_VENV, "python")
    await uv.pip_install(
        _soldr_maturin_install_request(python),
        env=_env.child_env(host_env),
        stdio_mode=StdioMode.INHERIT,
    )

    await AsyncReleaseProbeClient(
        options=AsyncReleaseProbeOptions(base_env=_env.child_env(host_env)),
        transport=probe_transport,
    ).check_dist_version(
        python,
        SOLDR_MATURIN_PACKAGE,
        SOLDR_MATURIN_VERSION,
        inherited_output=True,
    )
    maturin_path = venv_executable(SOLDR_MATURIN_VENV, "maturin")
    target_env = with_toolchain_shims(target_env, SOLDR_TOOLCHAIN_SHIMS, rustc)
    print(f"setup-soldr wheel target: {target}", flush=True)
    print("Soldr PEP 517 profile: release", flush=True)
    print(
        f"Maturin distribution: {SOLDR_MATURIN_REQUIREMENT} (source-built)", flush=True
    )
    maturin = AsyncMaturinClient(
        AsyncMaturinOptions(program=str(maturin_path)),
        transport=maturin_transport,
    )
    await maturin.build(
        _maturin_build_request(target),
        env=_env.child_env(target_env),
        stdio_mode=StdioMode.INHERIT,
    )


class CliArgs(NamedTuple):
    target: str
    hook: str
    github_env: Path | None


def parse_cli(argv: Sequence[str] | None = None) -> CliArgs:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", required=True, choices=sorted(RELEASE_TARGETS))
    parser.add_argument("--hook", required=True)
    parser.add_argument(
        "--github-env",
        type=Path,
        help="Optional soldr prepare --github-env file for local/Docker reproduction.",
    )
    raw = parser.parse_args(argv)
    return CliArgs(target=raw.target, hook=raw.hook, github_env=raw.github_env)


def main(argv: Sequence[str] | None = None) -> int:
    args = parse_cli(argv)
    base_env = _env.snapshot()
    if args.github_env:
        base_env.update(read_github_env(args.github_env))
    asyncio.run(run_hook(target=args.target, hook=args.hook, base_env=base_env))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
