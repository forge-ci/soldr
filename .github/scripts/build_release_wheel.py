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
import json
import os
import shlex
import shutil
import subprocess
import sys
from collections.abc import Mapping, Sequence
from pathlib import Path
from types import MappingProxyType
from typing import cast

# Use regular-file capture without an installed Python dependency.
_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (Path(__file__).resolve().parent, _REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
# pylint: disable-next=wrong-import-position,wrong-import-order
from _ci_domain import is_windows_host  # noqa: E402
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    InvocationPlan,
    ProcessOutput,
    ReleaseProbeClient,
    TargetTriple,
    load_release_included_triples,
    read_rust_toolchain_channel,
    try_parse_target_triple,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._process import (  # noqa: E402  # pylint: disable=wrong-import-position
    run_captured,
)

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
    env.setdefault(EnvKey.CARGO_BUILD_JOBS.value, "2")
    env.setdefault(EnvKey.SOLDR_JOBS.value, "2")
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


def soldr_maturin_install_command(python: Path) -> list[str]:
    """Install the pinned downstream from its sdist without build caching."""

    return [
        "uv",
        "pip",
        "install",
        "--python",
        str(python),
        "--no-cache",
        "--no-binary",
        SOLDR_MATURIN_PACKAGE,
        SOLDR_MATURIN_REQUIREMENT,
        "patchelf; platform_system == 'Linux'",
    ]


def compatibility_for_target(target: str) -> str:
    """Return Maturin's release-wheel compatibility policy for *target*."""

    parsed = validate_target(target)
    if parsed.is_linux_gnu:
        return "manylinux_2_17"
    if parsed.is_linux_musl:
        return "musllinux_1_2"
    return "pypi"


def maturin_build_command(maturin: Path, target: str) -> list[str]:
    """Return the locked direct build command for the release target.

    soldr#3038: `--strip` is load-bearing for wheel size, not a nicety.
    `[profile.release]` deliberately keeps `strip = "none"` at the Cargo
    level -- the release archive's packaging step
    (`stage_release_binaries.py::stage_debug_symbols`) needs the fully
    linked, undisturbed binary as the input to its own `objcopy`/`strip`
    symbol carve-out. Left at that Cargo-level default, the wheel step
    would bundle the SAME unstripped binary maturin just linked --
    measured at soldr#3038: 36.7 MiB compressed, versus 9.8 MiB before this
    change. `--strip` tells maturin to strip its own copy at packaging
    time, independent of the Cargo profile and without touching the
    archive's separately-built binary at all (different `--target-dir`
    output, a wholly separate compile) -- measured with it: 10.3 MiB
    compressed, matching the historical wheel size. See
    docs/DEBUG_SIDECARS.md for the measured before/after.
    """

    return [
        str(maturin),
        "build",
        "--release",
        "--locked",
        "--strip",
        "--target",
        target,
        "--target-dir",
        "target",
        "--out",
        "dist",
        "--compatibility",
        compatibility_for_target(target),
    ]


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
    env.setdefault(EnvKey.CARGO_BUILD_JOBS.value, "2")
    env.setdefault(EnvKey.SOLDR_JOBS.value, "2")
    env.set_key(EnvKey.RUSTUP_TOOLCHAIN, SOLDR_TOOLCHAIN)
    return MappingProxyType(env)


def resolve_toolchain_rustc(driver: Path, env: Mapping[str, str]) -> Path:
    """Resolve rustc through the pinned Soldr without exposing its shim to probes."""

    completed = run_captured(
        [str(driver), "rustup", "which", "rustc"],
        check=True,
        env=_env.child_env(env),
        capture_stdout=True,
        text=True,
    )
    rustc = Path(completed.stdout.strip())
    if not rustc.is_file():
        raise RuntimeError(f"Soldr resolved a missing rustc: {rustc}")
    return rustc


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


def run_hook(*, target: str, hook: str, base_env: Mapping[str, str]) -> None:
    command = shlex.split(hook)
    if command != ["python", "-m", "build", "--wheel"]:
        raise ValueError(f"unexpected setup-soldr target wheel hook: {hook!r}")
    target_env = build_environment(target, base_env)
    driver = resolve_soldr_driver(target_env)
    host_env = source_build_environment(target_env)
    run(
        [
            str(driver),
            "toolchain",
            "link",
            "--shim-dir",
            str(SOLDR_TOOLCHAIN_SHIMS),
            "--force",
        ],
        env=_env.child_env(host_env),
    )
    rustc = resolve_toolchain_rustc(driver, host_env)
    host_env = with_toolchain_shims(host_env, SOLDR_TOOLCHAIN_SHIMS, rustc)
    run(
        [
            "uv",
            "venv",
            "--python",
            sys.executable,
            "--clear",
            str(SOLDR_MATURIN_VENV),
        ],
        env=_env.child_env(host_env),
    )
    python = venv_executable(SOLDR_MATURIN_VENV, "python")
    run(soldr_maturin_install_command(python), env=_env.child_env(host_env))

    def _run_probe_transport(plan: InvocationPlan) -> ProcessOutput:
        run(list(plan.argv), env=_env.child_env(host_env))
        return ProcessOutput(returncode=0, stdout="", stderr="")

    ReleaseProbeClient(transport=_run_probe_transport).check_dist_version(
        python,
        SOLDR_MATURIN_PACKAGE,
        SOLDR_MATURIN_VERSION,
        inherited_output=True,
    )
    maturin = venv_executable(SOLDR_MATURIN_VENV, "maturin")
    target_env = with_toolchain_shims(target_env, SOLDR_TOOLCHAIN_SHIMS, rustc)
    print(f"setup-soldr wheel target: {target}", flush=True)
    print("Soldr PEP 517 profile: release", flush=True)
    print(
        f"Maturin distribution: {SOLDR_MATURIN_REQUIREMENT} (source-built)", flush=True
    )
    run(maturin_build_command(maturin, target), env=_env.child_env(target_env))


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", required=True, choices=sorted(RELEASE_TARGETS))
    parser.add_argument("--hook", required=True)
    parser.add_argument(
        "--github-env",
        type=Path,
        help="Optional soldr prepare --github-env file for local/Docker reproduction.",
    )
    args = parser.parse_args(argv)
    base_env = _env.snapshot()
    if args.github_env:
        base_env.update(read_github_env(args.github_env))
    run_hook(target=args.target, hook=args.hook, base_env=base_env)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
