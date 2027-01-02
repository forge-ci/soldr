#!/usr/bin/env python3
"""Exercise the catalogue-backed GNU lifecycle without a host or Zig fallback.

This runs on Linux CI after Soldr itself has been built.  Its temporary
fixture makes cc-rs compile C and C++, invokes the CMake binary exported by
``soldr prepare --github-env``, probes zlib through pkg-config, and verifies
the produced ELF.  Nothing is retained after the process exits.
"""

from __future__ import annotations

import argparse
import asyncio
import json
import platform
import re
import subprocess
import sys
import tempfile
from collections.abc import Mapping
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from types import MappingProxyType
from typing import NamedTuple, Protocol

# Use regular-file capture without an installed Python dependency.
_BOOT_ROOT = Path(__file__).resolve().parents[2]
for _p in (_BOOT_ROOT / "src", _BOOT_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncSoldrClient,
    AsyncSoldrError,
    AsyncSoldrOptions,
    SoldrBrokerAction,
    SoldrBuildRequest,
    SoldrDaemonAction,
    SoldrEnvJsonRequest,
    SoldrPrepareRequest,
    StdioMode,
)

from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

# pylint: disable-next=wrong-import-position
from soldr._process import (  # noqa: E402 -- source-relative bootstrap precedes this import
    run_captured,
)

TARGETS = {
    "x86_64-unknown-linux-gnu": ("x86_64", "Advanced Micro Devices X86-64"),
    "aarch64-unknown-linux-gnu": ("aarch64", "AArch64"),
}
VALID_ENV = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")
OUTER_SOLDR_ENV = (
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "SOLDR_BROKER_SERVICE",
    "SOLDR_INTERNAL_DAEMON_EXE",
    # A runner's read-only toolchain lower and shared tools root serve the GNU
    # toolchain in place, so the source and the restored root would be one and
    # the same directory and the archive restore could not be proven.
    "SOLDR_TOOLCHAIN_LOWER",
    "SOLDR_TOOLCHAIN_LOWER_STRICT",
    "SOLDR_SHARED_TOOLS_DIR",
    # Isolate private SOLDR_CACHE_DIR runs from the outer slot's shared Forge
    # zccache mount and node-cache daemon lock (soldr#5303).
    EnvKey.ZCCACHE_CACHE_DIR.value,
    EnvKey.SOLDR_FORGE_NODE_CACHE_DIR.value,
    EnvKey.SOLDR_MANAGED_ZCCACHE_CACHE_DIR.value,
)


@dataclass(frozen=True)
class PreparedEnvironment:
    """What `soldr prepare` yields for one target.

    `build_env` is the full environment a build needs, which necessarily
    inherits the ambient one. `managed` is only what soldr set, and is the only
    thing the no-Zig assertion may inspect.
    """

    build_env: MappingProxyType[str, str]
    managed: MappingProxyType[str, str]


@dataclass(frozen=True)
class ManagedRoots:
    """The managed GNU toolchain root and the sysroot inside it."""

    root: Path
    sysroot: Path


def fresh_checkout_env(
    source: Mapping[str, str] | None = None,
) -> MappingProxyType[str, str]:
    """Drop setup-soldr state before exercising the checkout-built binary."""
    env = _env.child_env(source)
    for name in OUTER_SOLDR_ENV:
        env.pop(name, None)
    return MappingProxyType(env)


def isolated_source_env(
    source_root: Path,
    source: Mapping[str, str] | None = None,
) -> MappingProxyType[str, str]:
    """Build a source-root env with private Soldr + zccache dirs.

    Keeps source-build out of the outer runner slot's `SOLDR_CACHE_DIR` and
    shared Forge node-cache mount so it never collides with a prior slot
    daemon's `root-owner.lock` (soldr#5303).
    """
    env = _env.child_env(
        fresh_checkout_env(source),
        values={
            EnvKey.SOLDR_CACHE_DIR: str(source_root),
            EnvKey.ZCCACHE_CACHE_DIR: str(source_root / "cache" / "zccache"),
        },
    )
    return MappingProxyType(env)


def isolated_restored_env(
    restored_root: Path,
    source: Mapping[str, str] | None = None,
) -> MappingProxyType[str, str]:
    """Build an offline restored-root env with isolated Soldr + zccache dirs.

    Prevents the restored root's daemon from colliding with a live daemon
    already holding an ambient runner `ZCCACHE_CACHE_DIR` or
    `SOLDR_FORGE_NODE_CACHE_DIR` (e.g. `/opt/forge-cache/zccache`) as writer.
    """
    env = _env.child_env(
        isolated_source_env(restored_root, source),
        values={EnvKey.SOLDR_TEST_NO_NETWORK: "1"},
    )
    return MappingProxyType(env)


def run(
    args: list[str], *, env: Mapping[str, str] | None = None, cwd: Path | None = None
) -> str:
    completed = run_captured(
        args,
        check=False,
        cwd=cwd,
        env=_env.child_env(env),
        text=True,
        capture_stdout=True,
        stderr=subprocess.STDOUT,
    )
    if completed.returncode:
        raise RuntimeError(
            f"command failed ({completed.returncode}): {' '.join(args)}\n{completed.stdout}"
        )
    return completed.stdout


def run_json(args: list[str], *, env: Mapping[str, str]) -> dict:
    """Run a `--json` command and parse its stdout alone.

    soldr reports slow phases on stderr, so output merged by `run` is not JSON
    on a busy host. The notices are passed on, and named if the parse fails.
    """
    completed = run_captured(
        args, check=False, env=_env.child_env(env), text=True, capture_output=True
    )
    if completed.stderr:
        print(completed.stderr, end="", file=sys.stderr, flush=True)
    if completed.returncode:
        raise RuntimeError(
            f"command failed ({completed.returncode}): {' '.join(args)}\n"
            f"{completed.stdout}"
        )
    try:
        return json.loads(completed.stdout)
    except json.JSONDecodeError as exc:
        raise RuntimeError(
            f"{' '.join(args)} did not print JSON ({exc}); stdout was:\n"
            f"{completed.stdout}"
        ) from exc


def stop_soldr_broker(soldr: str, env: Mapping[str, str]) -> None:
    # Routes are path-derived (soldr#2479), so this checkout-built binary's
    # broker is the isolated one; no program name is needed to reach it.
    client = AsyncSoldrClient(AsyncSoldrOptions(program=soldr))
    try:
        asyncio.run(
            client.broker(
                SoldrBrokerAction.STOP,
                env=_env.child_env(env),
                stdio_mode=StdioMode.INHERIT,
                deadline_secs=20.0,
                check=False,
            )
        )
    except (OSError, AsyncSoldrError) as exc:
        print(f"warning: best-effort isolated broker stop failed: {exc}", flush=True)


def stop_soldr_root(soldr: str, env: Mapping[str, str]) -> None:
    """Quiesce every soldr process writing under this root's cache dir."""
    client = AsyncSoldrClient(AsyncSoldrOptions(program=soldr))
    child_env = _env.child_env(env)
    try:
        asyncio.run(
            client.daemon(
                SoldrDaemonAction.STOP,
                env=child_env,
                stdio_mode=StdioMode.INHERIT,
                deadline_secs=30.0,
                check=False,
            )
        )
    except (OSError, AsyncSoldrError) as exc:
        print(
            f"warning: best-effort isolated `daemon stop` failed: {exc}",
            flush=True,
        )
    try:
        asyncio.run(
            client.broker(
                SoldrBrokerAction.STOP,
                env=child_env,
                stdio_mode=StdioMode.INHERIT,
                deadline_secs=30.0,
                check=False,
            )
        )
    except (OSError, AsyncSoldrError) as exc:
        print(
            f"warning: best-effort isolated `broker stop` failed: {exc}",
            flush=True,
        )


def read_github_env(path: Path) -> MappingProxyType[str, str]:
    values: dict[str, str] = {}
    for raw in path.read_text(encoding="utf-8").splitlines():
        key, separator, value = raw.partition("=")
        if separator and VALID_ENV.fullmatch(key):
            values[key] = value
    return MappingProxyType(values)


ZIG_TOKEN = re.compile(
    r"(?<![0-9a-z])(cargo-zigbuild|zigbuild|ziglang|zig)(?![0-9a-z])"
)


def require_no_zig(text: str, context: str) -> None:
    # Token match, not substring: a mkdtemp suffix once rolled the letters
    # `fhzig4jt` into the scanned output and failed a healthy zig-free run.
    # Real zig references (`zig cc`, `/zig/`, `cargo-zigbuild`, `ziglang`)
    # always appear delimited by non-alphanumerics.
    match = ZIG_TOKEN.search(text.lower())
    if match:
        raise RuntimeError(
            f"{context} unexpectedly references {match.group(1)}: {text}"
        )


class _ToolchainFamily(Enum):
    LINUX_GNU = "linux-gnu"
    OTHER = "other"


class _PlatformProvider(Enum):
    SOLDR_TOOLCHAIN = "soldr-toolchain"
    OTHER = "other"


# stringly: edge
def _parse_toolchain_family(raw: object) -> _ToolchainFamily:
    return _ToolchainFamily.LINUX_GNU if raw == "linux-gnu" else _ToolchainFamily.OTHER


# stringly: edge
def _parse_platform_provider(raw: object) -> _PlatformProvider:
    return (
        _PlatformProvider.SOLDR_TOOLCHAIN
        if raw == "soldr-toolchain"
        else _PlatformProvider.OTHER
    )


@dataclass(frozen=True)
class _TargetPlanSummary:
    family: _ToolchainFamily
    provider: _PlatformProvider
    cache_identity: str
    rendered: str


# pyrighter: edge
def _parse_target_plan(raw_json: str) -> _TargetPlanSummary:
    try:
        payload = json.loads(raw_json)
    except json.JSONDecodeError as exc:
        raise RuntimeError(f"soldr env --json did not print JSON: {raw_json}") from exc
    plan = payload["target_plan"]
    rendered = json.dumps(plan, sort_keys=True)
    return _TargetPlanSummary(
        family=_parse_toolchain_family(plan["toolchain"]["family"]),
        provider=_parse_platform_provider(plan["platform"]["provider"]),
        cache_identity=str(plan["cache_identity"]),
        rendered=rendered,
    )


def assert_plan(soldr: str, target: str, env: Mapping[str, str]) -> None:
    client = AsyncSoldrClient(AsyncSoldrOptions(program=soldr))
    try:
        res = asyncio.run(
            client.execute(
                SoldrEnvJsonRequest(target=target),
                env=_env.child_env(env),
                check=True,
            )
        )
    except AsyncSoldrError as exc:
        raise RuntimeError(str(exc)) from exc
    if res.stderr:
        print(res.stderr, end="", file=sys.stderr, flush=True)
    summary = _parse_target_plan(res.stdout)
    require_no_zig(summary.rendered, "GNU target plan")
    if summary.family is not _ToolchainFamily.LINUX_GNU:
        raise RuntimeError(f"unexpected GNU toolchain family: {summary.rendered}")
    if summary.provider is not _PlatformProvider.SOLDR_TOOLCHAIN:
        raise RuntimeError(f"GNU plan lost catalogue provider: {summary.rendered}")
    if not summary.cache_identity.startswith("gnu-linux-toolchain/"):
        raise RuntimeError(
            f"GNU plan lost deterministic cache identity: {summary.rendered}"
        )


def prepare(
    soldr: str,
    target: str,
    env_file: Path,
    *,
    env: Mapping[str, str] | None = None,
    save: Path | None = None,
    restore: Path | None = None,
) -> PreparedEnvironment:
    """Run `soldr prepare`; return the build environment and what soldr wrote.

    Deliberately two values (see `PreparedEnvironment`).
    """
    client = AsyncSoldrClient(AsyncSoldrOptions(program=soldr))
    res = asyncio.run(
        client.prepare(
            SoldrPrepareRequest(
                target=target, github_env=env_file, save=save, restore=restore
            ),
            env=_env.child_env(env),
            stdio_mode=StdioMode.MERGE_STDERR,
            check=False,
        )
    )
    if res.returncode:
        raise RuntimeError(
            f"soldr prepare failed ({res.returncode}) for {target}\n{res.stdout}"
        )
    output = res.stdout
    require_no_zig(output, "GNU preparation")
    # soldr#3081: the target-scoped pkg-config keys are hyphenated, which is
    # legal in GITHUB_ENV (and GitHub exports them fine) but falls outside
    # VALID_ENV, so they never reach `managed` -- the same reason
    # PKG_CONFIG_PATH_<triple> has never appeared there. Assert this one
    # against the raw file instead of widening the parser.
    raw_env = env_file.read_text(encoding="utf-8")
    if f"PKG_CONFIG_ALLOW_CROSS_{target}=1" not in raw_env.splitlines():
        raise RuntimeError(
            "pkg-config cross probing was not enabled for the managed target"
        )
    managed = read_github_env(env_file)
    prepared_env = _env.child_env(env)
    prepared_env.update(managed)
    return PreparedEnvironment(MappingProxyType(prepared_env), managed)


def assert_managed_environment(  # noqa: C901
    env: Mapping[str, str], target: str, managed: Mapping[str, str]
) -> ManagedRoots:
    suffix = target.replace("-", "_")
    upper = suffix.upper()
    root = Path(env["SOLDR_GNU_LINUX_TOOLCHAIN_ROOT"])
    sysroot = Path(env["SOLDR_GNU_LINUX_SYSROOT"])
    if not root.is_dir() or not sysroot.is_dir() or root not in sysroot.parents:
        raise RuntimeError(f"invalid managed GNU root/sysroot: {root} / {sysroot}")
    required = {
        f"CC_{suffix}": "gcc",
        f"CXX_{suffix}": "g++",
        f"AR_{suffix}": "ar",
        f"RANLIB_{suffix}": "ranlib",
        f"CARGO_TARGET_{upper}_LINKER": "gcc",
        "CMAKE_C_COMPILER": "gcc",
        "CMAKE_CXX_COMPILER": "g++",
        "CMAKE_AR": "ar",
        "CMAKE_RANLIB": "ranlib",
        "CMAKE_LINKER": "ld",
    }
    for key, tool in required.items():
        value = Path(env[key])
        if (
            not value.is_file()
            or root not in value.parents
            or not value.name.endswith(tool)
        ):
            raise RuntimeError(f"{key} is not a managed GNU {tool}: {value}")
        require_no_zig(str(value), key)
        run([str(value), "--version"], env=_env.child_env(env))
    host_arch = (
        platform.machine()
        .lower()
        .replace("amd64", "x86_64")
        .replace("arm64", "aarch64")
    )
    is_native_target = host_arch == TARGETS[target][0]
    for alias, source in (
        ("CC", "CMAKE_C_COMPILER"),
        ("CXX", "CMAKE_CXX_COMPILER"),
        ("AR", "CMAKE_AR"),
        ("RANLIB", "CMAKE_RANLIB"),
    ):
        if is_native_target and env.get(alias) != env[source]:
            raise RuntimeError(
                f"external CMake alias {alias} did not preserve {source}"
            )
        if not is_native_target and env.get(alias) == env[source]:
            raise RuntimeError(
                f"cross-target alias {alias} leaked the managed target compiler"
            )
    if Path(env["CMAKE_SYSROOT"]) != sysroot:
        raise RuntimeError(
            f"CMAKE_SYSROOT does not select the managed sysroot: {env['CMAKE_SYSROOT']}"
        )
    # soldr#3081: PKG_CONFIG_SYSROOT_DIR is deliberately not exported -- it
    # prefixes the already-absolute -L/-I paths that soldr's managed syslib
    # .pc files emit. Cross probing is unlocked with ALLOW_CROSS instead.
    if "PKG_CONFIG_SYSROOT_DIR" in managed:
        raise RuntimeError("PKG_CONFIG_SYSROOT_DIR must not be exported (soldr#3081)")
    if str(sysroot) not in env["PKG_CONFIG_LIBDIR"]:
        raise RuntimeError("pkg-config did not receive the managed sysroot")
    if "--sysroot=" + str(sysroot) not in env[f"CFLAGS_{suffix}"]:
        raise RuntimeError("C compiler flags did not carry the managed sysroot")
    # Only the variables soldr wrote. Scanning the whole environment matched
    # any ambient value containing "zig" -- including GITHUB_HEAD_REF, so a
    # branch named `...-xwin-zig-optin` failed this lane with "prepared GNU
    # environment unexpectedly references zig: /bin/bash", naming an
    # unrelated value because the message prints the whole blob.
    require_no_zig("\n".join(managed.values()), "prepared GNU environment")
    return ManagedRoots(root, sysroot)


def write_fixture(root: Path) -> None:
    (root / "src").mkdir(parents=True)
    (root / "native").mkdir()
    (root / "cmake-probe").mkdir()
    (root / "Cargo.toml").write_text(
        """[package]
name = "gnu-toolchain-e2e"
version = "0.1.0"
edition = "2021"
build = "build.rs"

[build-dependencies]
cc = "1"
pkg-config = "0.3"
""",
        encoding="utf-8",
    )
    (root / "rust-toolchain.toml").write_text(
        '[toolchain]\nchannel = "nightly-2026-11-13"\n', encoding="utf-8"
    )
    (root / "src" / "main.rs").write_text(
        'extern "C" { fn cc_probe() -> i32; }\nfn main() { assert_eq!(unsafe { cc_probe() }, 7); }\n',
        encoding="utf-8",
    )
    (root / "native" / "probe.c").write_text(
        "int cc_probe(void) { return 7; }\n", encoding="utf-8"
    )
    (root / "native" / "probe.cc").write_text(
        'extern "C" int cxx_probe(void) { return 11; }\n', encoding="utf-8"
    )
    (root / "cmake-probe" / "CMakeLists.txt").write_text(
        """cmake_minimum_required(VERSION 3.20)
project(gnu_toolchain_probe LANGUAGES C CXX)
add_library(cmake_probe STATIC probe.c probe.cc)
install(TARGETS cmake_probe ARCHIVE DESTINATION lib)
""",
        encoding="utf-8",
    )
    (root / "cmake-probe" / "probe.c").write_text(
        "int cmake_c_probe(void) { return 1; }\n", encoding="utf-8"
    )
    (root / "cmake-probe" / "probe.cc").write_text(
        "int cmake_cxx_probe(void) { return 2; }\n", encoding="utf-8"
    )
    (root / "build.rs").write_text(
        """use std::{env, path::Path, process::Command};

fn cmake(args: &[String]) {
    let status = Command::new(env::var("CMAKE").expect("managed CMAKE"))
        .args(args)
        .status()
        .expect("run managed CMake");
    assert!(status.success(), "managed CMake failed");
}

fn cmake_definition(name: &str) -> String {
    format!("-D{name}={}", env::var(name).unwrap_or_else(|_| panic!("managed {name}")))
}

fn main() {
    cc::Build::new().file("native/probe.c").compile("cc_probe");
    cc::Build::new().cpp(true).file("native/probe.cc").compile("cxx_probe");
    pkg_config::Config::new().cargo_metadata(false).probe("zlib-ng").expect("managed pkg-config zlib-ng");
    let out = env::var("OUT_DIR").expect("OUT_DIR");
    let install = Path::new(&out).join("cmake-install");
    let build = Path::new(&out).join("cmake-build");
    cmake(&[
        "-S".into(),
        "cmake-probe".into(),
        "-B".into(),
        build.display().to_string(),
        "-DCMAKE_BUILD_TYPE=Release".into(),
        format!("-DCMAKE_INSTALL_PREFIX={}", install.display()),
        cmake_definition("CMAKE_C_COMPILER"),
        cmake_definition("CMAKE_CXX_COMPILER"),
        cmake_definition("CMAKE_AR"),
        cmake_definition("CMAKE_RANLIB"),
        cmake_definition("CMAKE_LINKER"),
        cmake_definition("CMAKE_SYSROOT"),
    ]);
    cmake(&[
        "--build".into(),
        build.display().to_string(),
        "--target".into(),
        "install".into(),
    ]);
    println!("cargo:rustc-link-search=native={}", install.join("lib").display());
    println!("cargo:rustc-link-lib=static=cmake_probe");
}
""",
        encoding="utf-8",
    )


def build_fixture(soldr: str, target: str, env: Mapping[str, str], work: Path) -> Path:
    fixture = work / "fixture"
    write_fixture(fixture)
    child_env = _env.child_env(
        env, values={EnvKey.CARGO_TARGET_DIR: str(work / "target")}
    )
    client = AsyncSoldrClient(AsyncSoldrOptions(program=soldr, cwd=fixture))
    res = asyncio.run(
        client.build(
            SoldrBuildRequest(
                release=True,
                target=target,
                manifest_path=fixture / "Cargo.toml",
            ),
            cwd=fixture,
            env=child_env,
            stdio_mode=StdioMode.MERGE_STDERR,
            check=False,
        )
    )
    if res.returncode:
        raise RuntimeError(
            f"soldr build failed ({res.returncode}) for {target}\n{res.stdout}"
        )
    output = res.stdout
    require_no_zig(output, "mixed-language GNU build")
    binary = work / "target" / target / "release" / "gnu-toolchain-e2e"
    if not binary.is_file():
        raise RuntimeError(f"expected fixture binary was not produced: {binary}")
    return binary


def verify_artifact(
    repo: Path, target: str, root: Path, binary: Path, env: Mapping[str, str]
) -> None:
    _, machine = TARGETS[target]
    readelf = next(root.glob("bin/*-readelf"), None)
    if readelf is None:
        raise RuntimeError(f"managed readelf is missing under {root}")
    header = run([str(readelf), "-h", str(binary)], env=_env.child_env(env))
    if machine not in header:
        raise RuntimeError(f"unexpected ELF machine for {target}: {header}")
    run(
        [
            sys.executable,
            str(repo / ".github/scripts/verify_glibc_baseline.py"),
            "--max-glibc",
            "2.17",
            str(binary),
        ],
        env=_env.child_env(env),
    )


class _CliArgs(NamedTuple):
    soldr: str
    target: str
    repo: Path


def parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None = None
) -> _CliArgs:
    raw = parser.parse_args(argv)
    return _CliArgs(soldr=raw.soldr, target=raw.target, repo=raw.repo)


class PrepareStep(Protocol):
    """The call shape of `prepare`; tests pass a typed fake."""

    def __call__(
        self,
        soldr: str,
        target: str,
        env_file: Path,
        *,
        env: Mapping[str, str] | None = None,
        save: Path | None = None,
        restore: Path | None = None,
    ) -> PreparedEnvironment: ...


class VerifyArtifactStep(Protocol):
    """The call shape of `verify_artifact`; tests pass a typed fake."""

    def __call__(
        self,
        repo: Path,
        target: str,
        root: Path,
        binary: Path,
        env: Mapping[str, str],
    ) -> None: ...


class AssertPlanStep(Protocol):
    """The call shape of `assert_plan`."""

    def __call__(self, soldr: str, target: str, env: Mapping[str, str], /) -> None: ...


class AssertEnvironmentStep(Protocol):
    """The call shape of `assert_managed_environment`."""

    def __call__(
        self, env: Mapping[str, str], target: str, managed: Mapping[str, str], /
    ) -> ManagedRoots: ...


class BuildFixtureStep(Protocol):
    """The call shape of `build_fixture`."""

    def __call__(
        self, soldr: str, target: str, env: Mapping[str, str], work: Path, /
    ) -> Path: ...


class StopStep(Protocol):
    """The call shape of `stop_soldr_root` and `stop_soldr_broker`."""

    def __call__(self, soldr: str, env: Mapping[str, str], /) -> None: ...


@dataclass(frozen=True)
class E2ESeams:
    """The steps `main` drives; the real ones unless a test passes typed fakes."""

    assert_plan: AssertPlanStep = assert_plan
    prepare: PrepareStep = prepare
    assert_managed_environment: AssertEnvironmentStep = assert_managed_environment
    build_fixture: BuildFixtureStep = build_fixture
    verify_artifact: VerifyArtifactStep = verify_artifact
    stop_soldr_root: StopStep = stop_soldr_root
    stop_soldr_broker: StopStep = stop_soldr_broker


REAL_E2E_SEAMS = E2ESeams()


def main(argv: list[str] | None = None, *, seams: E2ESeams = REAL_E2E_SEAMS) -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--soldr", required=True)
    parser.add_argument("--target", required=True, choices=sorted(TARGETS))
    parser.add_argument("--repo", type=Path, required=True)
    args = parse_cli_args(parser, argv)
    soldr = str(Path(args.soldr).resolve())
    checkout_env = fresh_checkout_env()
    try:
        seams.assert_plan(soldr, args.target, checkout_env)
        with tempfile.TemporaryDirectory(
            prefix=f"soldr-gnu-e2e-{TARGETS[args.target][0]}-",
            # Safety net, not the fix: `stop_soldr_root` below is what stops
            # the writers. But a rmtree racing one straggler must not fail an
            # otherwise-passing end-to-end — the runner discards this whole
            # filesystem moments later, so an undeleted temp file is worth
            # exactly nothing next to a red lane on `main`.
            ignore_cleanup_errors=True,
        ) as raw:
            work = Path(raw)
            archive = work / "prepared.tar.zst"
            source_env = isolated_source_env(work / "source-soldr")
            source_stop_env: Mapping[str, str] = source_env
            try:
                source = seams.prepare(
                    soldr,
                    args.target,
                    work / "source-github.env",
                    env=_env.child_env(source_env),
                    save=archive,
                )
                source_stop_env = source.build_env
                source_roots = seams.assert_managed_environment(
                    source.build_env, args.target, source.managed
                )
                # Warm Cargo's fixture dependencies before proving that the restored
                # toolchain itself is enough when Soldr is forbidden from networking.
                seams.build_fixture(
                    soldr, args.target, source.build_env, work / "source-build"
                )
            finally:
                # Stop the source root's daemon and broker BEFORE starting
                # restored-build so Daemon #2 never collides with Daemon #1's
                # root ownership or embedded node-cache lock (soldr#5303).
                seams.stop_soldr_root(soldr, source_stop_env)

            restored_env = isolated_restored_env(work / "restored-soldr")
            try:
                restored = seams.prepare(
                    soldr,
                    args.target,
                    work / "restored-github.env",
                    env=_env.child_env(restored_env),
                    restore=archive,
                )
                roots = seams.assert_managed_environment(
                    restored.build_env, args.target, restored.managed
                )
                if roots.root == source_roots.root:
                    raise RuntimeError(
                        "prepare archive did not restore into the clean Soldr root"
                    )
                binary = seams.build_fixture(
                    soldr, args.target, restored.build_env, work / "restored-build"
                )
                seams.verify_artifact(
                    args.repo, args.target, roots.root, binary, restored.build_env
                )
            finally:
                # Stop everything that owns the restored root BEFORE
                # TemporaryDirectory.__exit__ rmtrees it (soldr#2521 B2): a live
                # daemon still writing under restored-soldr made teardown die
                # with "Directory not empty". The `finally` below stops the
                # checkout root's broker, which is a different root, and runs
                # only after cleanup has already been attempted.
                seams.stop_soldr_root(soldr, restored_env)
    finally:
        seams.stop_soldr_broker(soldr, checkout_env)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
