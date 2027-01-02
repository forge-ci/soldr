#!/usr/bin/env python3
"""Classify path-scoped PR and merge_group diffs for canonical CI (soldr#5440)."""

# pyright: strict

from __future__ import annotations

import argparse
import asyncio
import json
import subprocess
import sys
from collections.abc import Callable, Coroutine, Iterable, Mapping, Sequence
from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path, PurePosixPath
from typing import NamedTuple, TypedDict, cast

STDLIB_PYTHON_FLOOR = (3, 10)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"ci_path_policy.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

# Dependency-free typed Git client also works when invoked by absolute path.
_BOOT_ROOT = Path(__file__).resolve().parents[2]
for _p in (_BOOT_ROOT / "src", _BOOT_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncGitClient,
    AsyncGitError,
    AsyncGitOptions,
    DiffFilter,
    DiffHead,
    DiffRevision,
    OptionalLocks,
    Revision,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position


class PathEventKind(Enum):
    PULL_REQUEST = "pull_request"
    MERGE_GROUP = "merge_group"
    PUSH = "push"
    OTHER = "other"


ZERO_SHA = "0" * 40


# stringly: edge
def parse_path_event(raw: str) -> PathEventKind:
    cleaned = raw.strip().lower()
    if cleaned == PathEventKind.PULL_REQUEST.value:
        return PathEventKind.PULL_REQUEST
    if cleaned == PathEventKind.MERGE_GROUP.value:
        return PathEventKind.MERGE_GROUP
    if cleaned == PathEventKind.PUSH.value:
        return PathEventKind.PUSH
    return PathEventKind.OTHER


# Exact paths read at compile time (include_str!/include_bytes!) or runtime by
# Rust workspace builds and crates/soldr-cli/tests/guards/. Changes here MUST
# always keep rust_changed=true.
RUST_COUPLED_EXACT_PATHS: frozenset[str] = frozenset(
    {
        "docs/env.json",
        "ci/local_gate.py",
        "ci/audit-policy-cases.json",
        "ci/canonical-targets.json",
        "ci/target-run-ownership.json",
        "src/soldr/_bundle_bins.py",
        "src/soldr/_async_process.py",
        "src/soldr/_soldr_manifest.py",
        "src/soldr/_soldr_client.py",
        "src/soldr/_env.py",
        "src/soldr/_env_keys.py",
    }
)

# Prefixes containing Rust code, build/workflow/action wiring, or fixtures
# read by Rust unit/integration/guard tests. Changes here ALWAYS keep
# rust_changed=true (even for .md files such as crate benchmark fixtures).
RUST_COUPLED_PREFIXES: tuple[str, ...] = (
    "crates/",
    "dylints/",
    "_vender/",
    "contracts/",
    ".cargo/",
    ".github/workflows/",
    ".github/actions/",
    "ci/fixtures/",
    "tests/fixtures/",
)

# Explicit non-Rust allowlist (fail-closed: anything outside this set keeps
# rust_changed=true).
NON_RUST_PREFIXES: tuple[str, ...] = (
    ".claude/",
    ".codex/",
    ".agents/",
    ".github/scripts/",
    "tests/",
)
NON_RUST_TOP_LEVEL_CI_SUFFIXES: frozenset[str] = frozenset(
    {".py", ".json", ".txt", ".toml"}
)
NON_RUST_ROOT_FILES: frozenset[str] = frozenset(
    {"push", "lint", "test", ".coderabbit.yaml"}
)

# Prefixes whose edits require compiling and testing `soldr-ui` and the `ui`
# feature on `soldr-cli` (soldr#5475).
UI_COUPLED_PREFIXES: tuple[str, ...] = (
    "crates/soldr-ui/",
    "_vender/kernal-api/",
)

# Exact paths that wire `soldr-ui` into `soldr-cli`, alter workspace/lockfile
# feature graphs, or change the Rust toolchain (soldr#5475). Stored lowercase
# because `is_ui_coupled_path` compares against `normalized(path).lower()`.
UI_COUPLED_EXACT_PATHS: frozenset[str] = frozenset(
    {
        "cargo.toml",
        "cargo.lock",
        "rust-toolchain.toml",
        ".cargo/config.toml",
        ".cargo/config",
        "crates/soldr-cli/cargo.toml",
        "crates/soldr-cli/build.rs",
        "crates/soldr-cli/src/ui_cmd.rs",
        "crates/soldr-cli/src/binaries.rs",
        "crates/soldr-cli/src/binaries_shims.rs",
        "crates/soldr-cli/src/binaries_tests.rs",
        "crates/soldr-cli/src/multicall.rs",
        "crates/soldr-cli/src/cli_args.rs",
        "crates/soldr-cli/src/cli_args_tests.rs",
        "crates/soldr-cli/src/reentrancy_guard_tests.rs",
    }
)


# Exact paths that legitimately invalidate third-party zccache keys or
# compiler/codegen toolchain identity (soldr#5748). Stored lowercase because
# `is_cache_invalidation_path` compares against `normalized(path).lower()`.
CACHE_INVALIDATION_EXACT_PATHS: frozenset[str] = frozenset(
    {
        "cargo.lock",
        "cargo.toml",
        "rust-toolchain.toml",
        "crates/soldr-fetch/src/fetch/forge-pins.json",
        ".cargo/config.toml",
        ".cargo/config",
    }
)
DYLINT_CACHE_INVALIDATION_FILENAMES: frozenset[str] = frozenset(
    {
        "cargo.lock",
        "rust-toolchain.toml",
    }
)


def normalized(path: str) -> str:
    path = str(PurePosixPath(path.replace("\\", "/")))
    return path[2:] if path.startswith("./") else path


def is_docs_only_path(path: str) -> bool:
    norm = normalized(path).lower()
    if (
        not norm
        or norm in RUST_COUPLED_EXACT_PATHS
        or norm.startswith(RUST_COUPLED_PREFIXES)
    ):
        return False
    name = PurePosixPath(norm).name
    return (
        norm.endswith(".md")
        or norm.startswith("docs/")
        or norm.startswith(".github/issue_template/")
        or norm.startswith(".github/pull_request_template")
        or name.startswith("license")
    )


def is_non_rust_only_path(path: str) -> bool:
    """Return True iff *path* cannot affect any Rust build or Rust test."""

    norm = normalized(path).lower()
    if (
        not norm
        or norm in RUST_COUPLED_EXACT_PATHS
        or norm.startswith(RUST_COUPLED_PREFIXES)
    ):
        return False
    if is_docs_only_path(norm):
        return True
    if norm.startswith(NON_RUST_PREFIXES):
        return True
    if norm.startswith("src/soldr/") and norm.endswith(".py"):
        return True
    pure = PurePosixPath(norm)
    if (
        pure.parent == PurePosixPath("ci")
        and pure.suffix in NON_RUST_TOP_LEVEL_CI_SUFFIXES
    ):
        return True
    return norm in NON_RUST_ROOT_FILES


# Paths that cannot affect any Rust compile/Clippy/Dylint pass (mirrors
# ci/cross_dylint.py; `tests/fixtures/` is excluded because Rust tests read it).
NON_RUST_COMPILE_PREFIXES: tuple[str, ...] = (
    ".github/",
    "docs/",
    "tests/",
    ".claude/",
    ".codex/",
    ".agents/",
)
NON_RUST_COMPILE_ROOT_FILES: frozenset[str] = frozenset({"ci.toml"})
TARGET_SENSITIVE_FILENAMES: frozenset[str] = frozenset({"cargo.toml", "build.rs"})


def is_non_rust_compile_path(path: str) -> bool:
    """Return True iff *path* cannot reach any Rust compile pass."""
    norm_lower = normalized(path).lower()
    if not norm_lower or norm_lower.startswith("tests/fixtures/"):
        return False
    if norm_lower.startswith(NON_RUST_COMPILE_PREFIXES):
        return True
    return "/" not in norm_lower and (
        norm_lower.endswith(".md") or norm_lower in NON_RUST_COMPILE_ROOT_FILES
    )


def is_target_independent_crate_path(path: str) -> bool:
    """Return True iff *path* lives in a non-platform crate without target-sensitive manifests."""
    norm_lower = normalized(path).lower()
    if not norm_lower.startswith("crates/") or norm_lower.startswith(
        "crates/soldr-platform/"
    ):
        return False
    parts = norm_lower.split("/")
    if len(parts) < 3:
        return False
    return parts[-1] not in TARGET_SENSITIVE_FILENAMES


def is_ui_coupled_path(path: str) -> bool:
    """Return True iff *path* can affect `soldr-ui` or `soldr-cli`'s `ui` feature."""

    norm = normalized(path).lower()
    if not norm:
        return True
    return norm in UI_COUPLED_EXACT_PATHS or norm.startswith(UI_COUPLED_PREFIXES)


def is_cache_invalidation_path(path: str) -> bool:
    """Return True iff *path* legitimately invalidates warm third-party zccache keys (soldr#5748).

    True ONLY for root `Cargo.lock`, `dylints/**/Cargo.lock`, root `Cargo.toml`,
    root `rust-toolchain.toml`, `dylints/**/rust-toolchain.toml`,
    `crates/soldr-fetch/src/fetch/forge-pins.json`, and `.cargo/config.toml` /
    `.cargo/config`.
    """

    norm = normalized(path).lower()
    if not norm:
        return False
    if norm in CACHE_INVALIDATION_EXACT_PATHS:
        return True
    return (
        norm.startswith("dylints/")
        and PurePosixPath(norm).name in DYLINT_CACHE_INVALIDATION_FILENAMES
    )


class SelectorDomain(Enum):
    """Closed set of selector domains emitted by :func:`classify_target_scope`."""

    CORE = "core"
    TOOLCHAIN = "toolchain"
    SYSROOT = "sysroot"
    PLATFORM = "platform"
    BROKER = "broker"
    DAEMON = "daemon"
    CARGO = "cargo"
    WHEEL = "wheel"
    CACHE = "cache"


# stringly: edge
def _serialize_domains(domains: Iterable[SelectorDomain]) -> tuple[str, ...]:
    return tuple(sorted({domain.value for domain in domains}))


SELECTOR_DOMAINS: frozenset[str] = frozenset(_serialize_domains(SelectorDomain))
_ALL_SELECTOR_DOMAINS: tuple[str, ...] = _serialize_domains(SelectorDomain)

# Linux GNU sysroot/toolchain/smoke paths (all stored lowercase).
LINUX_GNU_SYSROOT_PATHS: frozenset[str] = frozenset(
    {
        "crates/soldr-fetch/src/fetch/alsa_sysroot.rs",
        "crates/soldr-fetch/src/fetch/xcb_sysroot.rs",
        "crates/soldr-fetch/src/fetch/libuuid_sysroot.rs",
    }
)
LINUX_GNU_EXACT_PATHS: frozenset[str] = LINUX_GNU_SYSROOT_PATHS | frozenset(
    {
        "crates/soldr-fetch/src/fetch/gnu_linux_toolchain.rs",
        "crates/soldr-fetch/src/fetch/catalogue_linux_host.rs",
        "crates/soldr-cli/src/target_lifecycle/gnu_bundle.rs",
        ".github/scripts/assert_native_gnu_prepare.py",
        ".github/scripts/glibc_container_smoke.py",
        ".github/scripts/gnu_linux_toolchain_e2e.py",
        ".github/scripts/verify_glibc_baseline.py",
    }
)

# Linux musl toolchain/host/smoke paths.
LINUX_MUSL_EXACT_PATHS: frozenset[str] = frozenset(
    {
        "crates/soldr-fetch/src/fetch/musl_linux_toolchain.rs",
        "crates/soldr-cli/src/musl_host.rs",
        "crates/soldr-cli/src/target_lifecycle/musl_bundle.rs",
        "ci/alpine_musl_host_e2e.py",
        ".github/scripts/smoke_musl_binary.py",
        ".github/scripts/smoke_musllinux_wheel.py",
    }
)
LINUX_MUSL_PREFIXES: tuple[str, ...] = ("ci/docker-aarch64-musl-cross/",)

# Windows MSVC toolchain/sysroot/smoke paths.
WINDOWS_MSVC_EXACT_PATHS: frozenset[str] = frozenset(
    {
        "crates/soldr-cli/src/blessed_build_xwin.rs",
        "crates/soldr-cli/src/cc_msvc_driver.rs",
        "crates/soldr-cli/src/optimize_windows.rs",
        "crates/soldr-cli/tests/toolchain_env/msvc_host_discovery_windows.rs",
        ".github/scripts/windows_msvc_cache_roundtrip.py",
        ".github/scripts/windows-msys-default-msvc.sh",
    }
)
WINDOWS_MSVC_PREFIXES: tuple[str, ...] = (
    "ci/docker-aarch64-windows-msvc-cross/",
    "crates/soldr-cli/tests/fixtures/windows-msvc-default/",
)

# Windows GNU toolchain/smoke paths.
WINDOWS_GNU_EXACT_PATHS: frozenset[str] = frozenset(
    {
        "crates/soldr-fetch/src/fetch/mingw_w64_gcc.rs",
        ".github/scripts/win_gnu_link_smoke.py",
        ".github/workflows/win-gnu-smoke.yml",
    }
)

# Windows platform test/runtime paths affecting both MSVC and GNU targets.
WINDOWS_PLATFORM_EXACT_PATHS: frozenset[str] = frozenset(
    {
        "crates/soldr-platform/src/platform_win.rs",
        "crates/soldr-cli/tests/cache_gc/windows_delete_semantics.rs",
        "crates/soldr-cli/tests/guards/replay_nextest_windows.rs",
        "crates/soldr-daemon/tests/daemon_integration/daemon_windows_pipe_peer.rs",
    }
)
WINDOWS_PLATFORM_SUFFIXES: tuple[str, ...] = (
    "/windows_delete_semantics.rs",
    "/replay_nextest_windows.rs",
    "/daemon_windows_pipe_peer.rs",
)

# macOS platform/toolchain/SDK paths.
MACOS_EXACT_PATHS: frozenset[str] = frozenset(
    {
        "crates/soldr-platform/src/platform_macos.rs",
        "crates/soldr-cli/src/darwin_lld_config.rs",
        "crates/soldr-cli/src/blessed_build/darwin_arch.rs",
        "crates/soldr-cli/src/cargo_front_door/darwin_embed.rs",
        ".github/scripts/provision_macos_objcopy.py",
        ".github/scripts/verify_macos_min_version.py",
        "ci/make_universal2.py",
        ".github/workflows/macos-recovery-replay.yml",
        ".github/workflows/macos-universal2-probe.yml",
    }
)
MACOS_PREFIXES: tuple[str, ...] = (
    "crates/soldr-platform/src/platform_macos/",
    "ci/docker-darwin-cross/",
)

# Aligned with WHEEL_FILES in `.github/scripts/wheel_lane_policy.py`.
WHEEL_LANE_EXACT_PATHS: frozenset[str] = frozenset(
    {
        "crates/soldr-cli/src/wheel_cmd.rs",
        "pyproject.toml",
        ".github/workflows/ci.yml",
        ".github/workflows/auto-release.yml",
        ".github/scripts/prepare_release_wheel.py",
        ".github/scripts/build_release_wheel.py",
        ".github/scripts/wheel_lane_policy.py",
        ".github/scripts/verify_wheel_glibc.py",
        ".github/scripts/verify_glibc_baseline.py",
    }
)
PACKAGING_WHEEL_EXACT_PATHS: frozenset[str] = WHEEL_LANE_EXACT_PATHS | frozenset(
    {
        "crates/soldr-cli/tests/fetch_tools/cli_wheel.rs",
        ".github/scripts/smoke_release_wheel.py",
        ".github/scripts/install_soldr_maturin.py",
        ".github/scripts/wheel_bin_script_verify.py",
        ".github/scripts/wheel_filename_lints.py",
        ".github/scripts/verify_pypi_wheels.py",
    }
)

PEP517_EXACT_PATHS: frozenset[str] = frozenset(
    {
        "pyproject.toml",
        ".github/scripts/pep517_daemon_smoke.py",
        ".github/scripts/source_wheel_shim_smoke.py",
    }
)

SMOKE_GATE_EXACT_PATHS: frozenset[str] = frozenset(
    {
        "install.sh",
        "action.yml",
        ".github/workflows/setup-soldr-action.yml",
    }
)

# Shared cross-build / syslib / workflow / ownership primitives (fail-closed).
CROSS_SHARED_EXACT_PATHS: frozenset[str] = frozenset(
    {
        "crates/soldr-fetch/src/fetch/syslib_common.rs",
        "crates/soldr-fetch/src/fetch/syslib_common_tests.rs",
        "crates/soldr-fetch/src/fetch/toolchain_assets.rs",
        "crates/soldr-fetch/src/fetch/toolchain_assets_tests.rs",
        "crates/soldr-fetch/src/fetch/cross_tools.rs",
        "crates/soldr-fetch/src/fetch/zig.rs",
        "crates/soldr-cli/src/toolchain_assets_cmd.rs",
        "crates/soldr-cli/src/blessed_build.rs",
        "crates/soldr-cli/src/blessed_build_tests.rs",
        "crates/soldr-cli/src/target_lifecycle.rs",
        ".github/workflows/_ci-cross-build-linux.yml",
        ".github/workflows/_ci-target-run.yml",
        ".github/workflows/ci.yml",
        ".github/workflows/auto-release.yml",
        "ci/canonical-targets.json",
        "ci/target-run-ownership.json",
    }
)
WORKSPACE_MANIFEST_EXACT_PATHS: frozenset[str] = frozenset(
    {
        "cargo.toml",
        "cargo.lock",
        "rust-toolchain.toml",
        ".cargo/config.toml",
        ".cargo/config",
    }
)
TARGET_LIFECYCLE_SINGLE_FAMILY_PATHS: frozenset[str] = frozenset(
    {
        "crates/soldr-cli/src/target_lifecycle/gnu_bundle.rs",
        "crates/soldr-cli/src/target_lifecycle/musl_bundle.rs",
    }
)


class TargetScopeDict(TypedDict):
    """Typed JSON-serializable view of :class:`TargetScope` (PY-002)."""

    linux_gnu: bool
    linux_musl: bool
    windows_msvc: bool
    windows_gnu: bool
    macos: bool
    packaging_wheels: bool
    pep517: bool
    smoke_gates: bool
    cross_shared: bool
    selector_domains: list[str]


@dataclass(frozen=True)
class TargetScope:
    """Deterministic target-family and selector-domain classification (soldr#5822)."""

    linux_gnu: bool = False
    linux_musl: bool = False
    windows_msvc: bool = False
    windows_gnu: bool = False
    macos: bool = False
    packaging_wheels: bool = False
    pep517: bool = False
    smoke_gates: bool = False
    cross_shared: bool = False
    selector_domains: tuple[str, ...] = ()

    @classmethod
    def fail_closed(cls) -> TargetScope:
        """Return the fail-closed scope enabling every target family and domain."""
        return cls(
            linux_gnu=True,
            linux_musl=True,
            windows_msvc=True,
            windows_gnu=True,
            macos=True,
            packaging_wheels=True,
            pep517=True,
            smoke_gates=True,
            cross_shared=True,
            selector_domains=_ALL_SELECTOR_DOMAINS,
        )

    def any_target_family(self) -> bool:
        """Return True if any target-family, packaging, smoke, or cross-shared flag is set."""
        return (
            self.linux_gnu
            or self.linux_musl
            or self.windows_msvc
            or self.windows_gnu
            or self.macos
            or self.packaging_wheels
            or self.pep517
            or self.smoke_gates
            or self.cross_shared
        )

    def to_dict(self) -> TargetScopeDict:
        """Return a JSON-serializable typed mapping of all scope fields."""
        return {
            "linux_gnu": self.linux_gnu,
            "linux_musl": self.linux_musl,
            "windows_msvc": self.windows_msvc,
            "windows_gnu": self.windows_gnu,
            "macos": self.macos,
            "packaging_wheels": self.packaging_wheels,
            "pep517": self.pep517,
            "smoke_gates": self.smoke_gates,
            "cross_shared": self.cross_shared,
            "selector_domains": list(self.selector_domains),
        }


@dataclass
class _ScopeAccumulator:
    linux_gnu: bool = False
    linux_musl: bool = False
    windows_msvc: bool = False
    windows_gnu: bool = False
    macos: bool = False
    packaging_wheels: bool = False
    pep517: bool = False
    smoke_gates: bool = False
    cross_shared: bool = False
    domains: set[SelectorDomain] = field(default_factory=set)

    def build(self) -> TargetScope:
        return TargetScope(
            linux_gnu=self.linux_gnu,
            linux_musl=self.linux_musl,
            windows_msvc=self.windows_msvc,
            windows_gnu=self.windows_gnu,
            macos=self.macos,
            packaging_wheels=self.packaging_wheels,
            pep517=self.pep517,
            smoke_gates=self.smoke_gates,
            cross_shared=self.cross_shared,
            selector_domains=_serialize_domains(self.domains),
        )


def _normalize_scope_path(raw: str) -> str | None:
    cleaned = raw.strip()
    if not cleaned:
        return None
    norm = normalized(cleaned).lower()
    if not norm or norm in {".", ".."} or norm.startswith("../"):
        return None
    return norm


def _is_linux_gnu_path(norm: str) -> bool:
    return norm in LINUX_GNU_EXACT_PATHS


def _is_linux_musl_path(norm: str) -> bool:
    return norm in LINUX_MUSL_EXACT_PATHS or norm.startswith(LINUX_MUSL_PREFIXES)


def _is_linux_platform_path(norm: str) -> bool:
    return norm == "crates/soldr-platform/src/platform_linux.rs" or norm.startswith(
        "crates/soldr-platform/src/platform_linux/"
    )


def _is_windows_msvc_path(norm: str) -> bool:
    if norm in WINDOWS_MSVC_EXACT_PATHS or norm.startswith(WINDOWS_MSVC_PREFIXES):
        return True
    if not norm.endswith(".rs"):
        return False
    return (
        norm.startswith("crates/soldr-fetch/src/fetch/xwin_")
        or norm.startswith("crates/soldr-fetch/src/fetch/msvc_")
        or norm.startswith("crates/soldr-cli-build/src/msvc_host")
    )


def _is_windows_gnu_path(norm: str) -> bool:
    return norm in WINDOWS_GNU_EXACT_PATHS


def _is_windows_platform_path(norm: str) -> bool:
    return (
        norm in WINDOWS_PLATFORM_EXACT_PATHS
        or norm.startswith("crates/soldr-platform/src/platform_win/")
        or norm.endswith(WINDOWS_PLATFORM_SUFFIXES)
    )


def _is_macos_path(norm: str) -> bool:
    if norm in MACOS_EXACT_PATHS or norm.startswith(MACOS_PREFIXES):
        return True
    if not norm.endswith(".rs"):
        return False
    return norm.startswith("crates/soldr-fetch/src/fetch/apple_sdk") or norm.startswith(
        "crates/soldr-fetch/src/fetch/darwin_toolchain"
    )


def _is_packaging_wheel_path(norm: str) -> bool:
    return (
        norm in PACKAGING_WHEEL_EXACT_PATHS
        or norm.startswith("src/soldr/")
        or (norm.startswith("crates/soldr-cli/src/wheel_") and norm.endswith(".rs"))
    )


def _is_pep517_path(norm: str) -> bool:
    return norm in PEP517_EXACT_PATHS or norm.startswith("src/soldr/_pep517")


def _is_smoke_gate_path(norm: str) -> bool:
    if norm in SMOKE_GATE_EXACT_PATHS or norm.startswith(
        ".github/actions/setup-soldr/"
    ):
        return True
    if not norm.endswith(".rs"):
        return False
    return norm.startswith("crates/soldr-cli/src/cook") or norm.startswith(
        "crates/soldr-cli/src/cargo_front_door/cook_"
    )


def _is_cross_shared_path(norm: str) -> bool:
    if norm in CROSS_SHARED_EXACT_PATHS:
        return True
    if (
        norm.startswith("crates/soldr-fetch/src/fetch/")
        and norm.endswith("_sysroot.rs")
        and norm not in LINUX_GNU_SYSROOT_PATHS
    ):
        return True
    if norm.startswith("crates/soldr-cli/src/blessed_build/"):
        return norm != "crates/soldr-cli/src/blessed_build/darwin_arch.rs"
    if norm.startswith("crates/soldr-cli/src/target_lifecycle/"):
        return norm not in TARGET_LIFECYCLE_SINGLE_FAMILY_PATHS
    if not norm.endswith(".rs"):
        return False
    return (
        norm.startswith("crates/soldr-fetch/src/fetch/toolchain_")
        or norm.startswith("crates/soldr-fetch/src/fetch/llvm")
        or norm.startswith("crates/soldr-cli/src/blessed_build_crt")
    )


def _is_shared_platform_path(norm: str) -> bool:
    return norm.startswith("crates/soldr-platform/") and not (
        _is_linux_platform_path(norm)
        or _is_windows_platform_path(norm)
        or _is_macos_path(norm)
    )


def _apply_os_target_rules(norm: str, acc: _ScopeAccumulator) -> None:
    if _is_linux_gnu_path(norm):
        acc.linux_gnu = True
        acc.domains.update((SelectorDomain.SYSROOT, SelectorDomain.TOOLCHAIN))
    if _is_linux_musl_path(norm):
        acc.linux_musl = True
        acc.domains.update((SelectorDomain.TOOLCHAIN, SelectorDomain.SYSROOT))
    if _is_linux_platform_path(norm):
        acc.linux_gnu = True
        acc.linux_musl = True
        acc.domains.add(SelectorDomain.PLATFORM)
    if _is_windows_msvc_path(norm):
        acc.windows_msvc = True
        acc.domains.update((SelectorDomain.TOOLCHAIN, SelectorDomain.SYSROOT))
    if _is_windows_gnu_path(norm):
        acc.windows_gnu = True
        acc.domains.add(SelectorDomain.TOOLCHAIN)
    if _is_windows_platform_path(norm):
        acc.windows_msvc = True
        acc.windows_gnu = True
        acc.domains.add(SelectorDomain.PLATFORM)
    if _is_macos_path(norm):
        acc.macos = True
        acc.domains.update((SelectorDomain.PLATFORM, SelectorDomain.TOOLCHAIN))


def _apply_packaging_and_shared_rules(norm: str, acc: _ScopeAccumulator) -> None:
    if _is_packaging_wheel_path(norm):
        acc.packaging_wheels = True
        acc.domains.add(SelectorDomain.WHEEL)
    if _is_pep517_path(norm):
        acc.pep517 = True
        acc.domains.add(SelectorDomain.WHEEL)
    if _is_smoke_gate_path(norm):
        acc.smoke_gates = True
        acc.domains.add(SelectorDomain.CACHE)
    if _is_cross_shared_path(norm):
        acc.cross_shared = True
        acc.domains.update((SelectorDomain.TOOLCHAIN, SelectorDomain.SYSROOT))
    if norm in WORKSPACE_MANIFEST_EXACT_PATHS:
        acc.cross_shared = True
        acc.domains.update(
            (SelectorDomain.CORE, SelectorDomain.TOOLCHAIN, SelectorDomain.SYSROOT)
        )
    if _is_shared_platform_path(norm):
        acc.cross_shared = True
        acc.domains.add(SelectorDomain.PLATFORM)


def _apply_crate_domain_rules(norm: str, domains: set[SelectorDomain]) -> None:
    if norm.startswith(("crates/soldr-core/", "contracts/")):
        domains.add(SelectorDomain.CORE)
    if norm.startswith(
        (
            "crates/soldr-broker/",
            "crates/soldr-cli/src/broker_",
            "crates/soldr-cli/tests/broker/",
        )
    ):
        domains.add(SelectorDomain.BROKER)
    if norm.startswith(("crates/soldr-daemon/", "crates/soldr-agent/")):
        domains.add(SelectorDomain.DAEMON)
    if norm.startswith(("crates/soldr-cache/", "_vender/zccache/")):
        domains.add(SelectorDomain.CACHE)
    if norm.startswith(
        (
            "crates/soldr-cli/src/cargo_front_door/",
            "crates/soldr-cli/src/cargo_",
            "crates/soldr-cli/tests/cargo_front_door/",
        )
    ):
        domains.add(SelectorDomain.CARGO)


def classify_target_scope(paths: Sequence[str] | Iterable[str]) -> TargetScope:
    """Classify changed paths into deterministic target-family and domain flags.

    Fail-closed: an empty iterable or any empty/malformed path returns
    :meth:`TargetScope.fail_closed`.
    """
    acc = _ScopeAccumulator()
    seen_any = False
    for raw in paths:
        seen_any = True
        norm = _normalize_scope_path(raw)
        if norm is None:
            return TargetScope.fail_closed()
        _apply_os_target_rules(norm, acc)
        _apply_packaging_and_shared_rules(norm, acc)
        _apply_crate_domain_rules(norm, acc.domains)
    if not seen_any:
        return TargetScope.fail_closed()
    return acc.build()


@dataclass(frozen=True)
class PathSelection:
    """Job-level selections, emitted as ``name=value`` output lines."""

    docs_only: bool
    rust_changed: bool = True
    ui_changed: bool = True
    cache_invalidation_expected: bool = False
    target_scope: TargetScope = TargetScope()

    def output_lines(self) -> tuple[str, ...]:
        return (
            f"docs_only={str(self.docs_only).lower()}",
            f"rust_changed={str(self.rust_changed).lower()}",
            f"ui_changed={str(self.ui_changed).lower()}",
            f"cache_invalidation_expected={str(self.cache_invalidation_expected).lower()}",
        )


@dataclass(frozen=True)
class PullRequestRange:
    base_sha: str
    head_sha: str


def select(event_name: str, changed_paths: list[str] | None) -> PathSelection:
    """Return the selections for job-level GitHub expressions."""

    event_kind = parse_path_event(event_name)
    if event_kind is PathEventKind.OTHER or not changed_paths:
        return PathSelection(
            docs_only=False,
            rust_changed=True,
            ui_changed=True,
            cache_invalidation_expected=False,
            target_scope=TargetScope.fail_closed(),
        )
    cache_invalidation_expected = any(
        is_cache_invalidation_path(path) for path in changed_paths
    )
    if event_kind is PathEventKind.PUSH:
        return PathSelection(
            docs_only=False,
            rust_changed=True,
            ui_changed=True,
            cache_invalidation_expected=cache_invalidation_expected,
            target_scope=TargetScope.fail_closed(),
        )
    docs_only = all(is_docs_only_path(path) for path in changed_paths)
    rust_changed = not all(is_non_rust_only_path(path) for path in changed_paths)
    ui_changed = any(is_ui_coupled_path(path) for path in changed_paths)
    target_scope = classify_target_scope(changed_paths)
    return PathSelection(
        docs_only=docs_only,
        rust_changed=rust_changed,
        ui_changed=ui_changed,
        cache_invalidation_expected=cache_invalidation_expected,
        target_scope=target_scope,
    )


def _nonempty_sha(value: object) -> str | None:
    if not isinstance(value, str):
        return None
    cleaned = value.strip()
    return cleaned or None


def _non_zero_sha(value: object) -> str | None:
    sha = _nonempty_sha(value)
    if sha is None or sha == ZERO_SHA:
        return None
    return sha


@dataclass(frozen=True)
class EventShas:
    """Typed commit SHAs parsed eagerly once from a GitHub webhook payload."""

    pr_base: str | None = None
    pr_head: str | None = None
    merge_group_base: str | None = None
    merge_group_head: str | None = None
    push_before: str | None = None
    push_after: str | None = None


def _read_nested_sha(parent: object, outer_key: str, inner_key: str) -> str | None:
    if not isinstance(parent, Mapping):
        return None
    outer = cast(Mapping[str, object], parent).get(outer_key)
    if not isinstance(outer, Mapping):
        return None
    return _non_zero_sha(cast(Mapping[str, object], outer).get(inner_key))


def parse_event_shas(event_text: str) -> EventShas:
    """Parse all relevant base/head/before/after commit SHAs once at the edge."""
    if not event_text:
        return EventShas()
    try:
        parsed: object = json.loads(event_text)
    except ValueError:
        return EventShas()
    if not isinstance(parsed, Mapping):
        return EventShas()
    event_map = cast(Mapping[str, object], parsed)
    pr_raw = event_map.get("pull_request")
    return EventShas(
        pr_base=_read_nested_sha(pr_raw, "base", "sha"),
        pr_head=_read_nested_sha(pr_raw, "head", "sha"),
        merge_group_base=_read_nested_sha(event_map, "merge_group", "base_sha"),
        merge_group_head=_read_nested_sha(event_map, "merge_group", "head_sha"),
        push_before=_non_zero_sha(event_map.get("before")),
        push_after=_non_zero_sha(event_map.get("after")),
    )


def parse_pull_request_base_sha(event_text: str) -> str | None:
    """Read `pull_request.base.sha` from a webhook payload, or None."""
    return parse_event_shas(event_text).pr_base


def parse_pull_request_head_sha(event_text: str) -> str | None:
    """Read `pull_request.head.sha` from a webhook payload, or None."""
    return parse_event_shas(event_text).pr_head


def parse_merge_group_base_sha(event_text: str) -> str | None:
    """Read `merge_group.base_sha` from a webhook payload, or None."""
    return parse_event_shas(event_text).merge_group_base


def parse_merge_group_head_sha(event_text: str) -> str | None:
    """Read `merge_group.head_sha` from a webhook payload, or None."""
    return parse_event_shas(event_text).merge_group_head


def parse_push_before_sha(event_text: str) -> str | None:
    """Read `before` from a `push` payload, ignoring all-zeros SHAs."""
    return parse_event_shas(event_text).push_before


def parse_push_after_sha(event_text: str) -> str | None:
    """Read `after` from a `push` payload, ignoring all-zeros SHAs."""
    return parse_event_shas(event_text).push_after


async def resolve_head_parent_sha() -> str:
    """Resolve `HEAD^` to a full commit SHA, or empty string if unavailable."""
    try:
        return (await _git_client().rev_parse(Revision("HEAD^"))).strip()
    except (AsyncGitError, ValueError, OSError, subprocess.CalledProcessError):
        return ""


# stringly: edge
async def resolve_diff_base_sha(event_name: str, event_text: str) -> str:
    """Resolve the authoritative diff base SHA once across all CI events (GEN-043g).

    Order: `pull_request.base.sha` | `merge_group.base_sha` | `push.before`
    (excluding all-zeros) | `HEAD^`.
    """
    cleaned = event_name.strip().lower()
    if cleaned == "pull_request":
        if pr_base := parse_pull_request_base_sha(event_text):
            return pr_base
    elif cleaned == "merge_group":
        if mg_base := parse_merge_group_base_sha(event_text):
            return mg_base
    elif cleaned == "push":
        if push_before := parse_push_before_sha(event_text):
            return push_before
    return await resolve_head_parent_sha()


def parse_pull_request_range(event_text: str) -> PullRequestRange | None:
    """Read the base/head SHAs from a pull_request webhook payload."""

    if not event_text:
        return None
    try:
        parsed: object = json.loads(event_text)
    except ValueError:
        return None
    if not isinstance(parsed, dict):
        return None
    pr = cast(dict[str, object], parsed).get("pull_request")
    if not isinstance(pr, dict):
        return None
    pr_map = cast(dict[str, object], pr)
    base, head = pr_map.get("base"), pr_map.get("head")
    if not isinstance(base, dict) or not isinstance(head, dict):
        return None
    base_sha = _nonempty_sha(cast(dict[str, object], base).get("sha"))
    head_sha = _nonempty_sha(cast(dict[str, object], head).get("sha"))
    if base_sha is None or head_sha is None:
        return None
    return PullRequestRange(base_sha=base_sha, head_sha=head_sha)


def parse_merge_group_range(event_text: str) -> PullRequestRange | None:
    """Read the base_sha/head_sha from a merge_group webhook payload."""

    if not event_text:
        return None
    try:
        parsed: object = json.loads(event_text)
    except ValueError:
        return None
    if not isinstance(parsed, dict):
        return None
    group = cast(dict[str, object], parsed).get("merge_group")
    if not isinstance(group, dict):
        return None
    group_map = cast(dict[str, object], group)
    base_sha = _nonempty_sha(group_map.get("base_sha"))
    head_sha = _nonempty_sha(group_map.get("head_sha"))
    if base_sha is None or head_sha is None:
        return None
    return PullRequestRange(base_sha=base_sha, head_sha=head_sha)


def parse_push_range(event_text: str) -> PullRequestRange | None:
    """Read the before/after SHAs from a push webhook payload."""

    if not event_text:
        return None
    try:
        parsed: object = json.loads(event_text)
    except ValueError:
        return None
    if not isinstance(parsed, dict):
        return None
    payload = cast(dict[str, object], parsed)
    base_sha = _nonempty_sha(payload.get("before"))
    head_sha = _nonempty_sha(payload.get("after"))
    if base_sha is None or head_sha is None or set(base_sha) == {"0"}:
        return None
    return PullRequestRange(base_sha=base_sha, head_sha=head_sha)


def parse_diff_range(event_name: str, event_text: str) -> PullRequestRange | None:
    """Read the base/head SHAs for a pull_request, merge_group, or push payload."""

    event_kind = parse_path_event(event_name)
    if event_kind is PathEventKind.PULL_REQUEST:
        return parse_pull_request_range(event_text)
    if event_kind is PathEventKind.MERGE_GROUP:
        return parse_merge_group_range(event_text)
    if event_kind is PathEventKind.PUSH:
        return parse_push_range(event_text)
    return None


def _git_client() -> AsyncGitClient:
    return AsyncGitClient(Path.cwd(), AsyncGitOptions(locks=OptionalLocks.GIT_DEFAULT))


def _client(git: AsyncGitClient | None) -> AsyncGitClient:
    # Read the default at call time; a caller may pass its own client (tests do).
    return _git_client() if git is None else git


async def pull_request_paths(
    pull_request: PullRequestRange | None,
    *,
    triple_dot: bool = True,
    git: AsyncGitClient | None = None,
) -> list[str] | None:
    if pull_request is None:
        return None
    try:
        return list(
            await _client(git).diff_paths(
                Revision(pull_request.base_sha),
                DiffRevision(Revision(pull_request.head_sha)),
                triple_dot=triple_dot,
                nul_terminated=False,
                no_renames=False,
                diff_filter=DiffFilter.ALL_CHANGES,
            )
        )
    except (AsyncGitError, ValueError, OSError, subprocess.CalledProcessError):
        return None


async def changed_paths_for_event(
    event_name: str, event_text: str, *, git: AsyncGitClient | None = None
) -> list[str] | None:
    """Resolve changed paths for path-scoped events; None fails closed."""

    event_kind = parse_path_event(event_name)
    if event_kind is PathEventKind.OTHER:
        return None
    diff_range = parse_diff_range(event_name, event_text)
    if diff_range is not None:
        paths = await pull_request_paths(
            diff_range,
            triple_dot=(event_kind is not PathEventKind.PUSH),
            git=git,
        )
        if paths is not None:
            return paths
    if event_kind in (PathEventKind.MERGE_GROUP, PathEventKind.PUSH):
        # Fallback when base_sha/before is absent or unreachable on a
        # merge/push commit: diff against first parent; fail closed if git fails.
        try:
            return list(
                await _client(git).diff_paths(
                    Revision("HEAD^1"),
                    DiffHead(),
                    triple_dot=False,
                    nul_terminated=False,
                    no_renames=False,
                    diff_filter=DiffFilter.ALL_CHANGES,
                )
            )
        except (AsyncGitError, ValueError, OSError, subprocess.CalledProcessError):
            return None
    return None


async def changed_paths_for_push(
    event_text: str, *, diff_base_sha: str = ""
) -> list[str] | None:
    """Resolve changed paths for a `push` event against `diff_base_sha`..`HEAD`."""
    base = diff_base_sha.strip() or await resolve_diff_base_sha("push", event_text)
    if not base or base == ZERO_SHA:
        return None
    try:
        return list(
            await _git_client().diff_paths(
                Revision(base),
                DiffHead(),
                triple_dot=False,
                nul_terminated=False,
                no_renames=False,
                diff_filter=DiffFilter.ALL_CHANGES,
            )
        )
    except (AsyncGitError, ValueError, OSError, subprocess.CalledProcessError):
        return None


# stringly: edge
async def changed_paths_for_diff(
    event_name: str, event_text: str, *, diff_base_sha: str = ""
) -> list[str] | None:
    """Resolve changed paths across `pull_request`, `merge_group`, and `push` (GEN-043g).

    Returns `None` when the diff cannot be determined (callers fail closed).
    """
    cleaned = event_name.strip().lower()
    if cleaned in ("pull_request", "merge_group"):
        return await changed_paths_for_event(event_name, event_text)
    if cleaned == "push":
        return await changed_paths_for_push(event_text, diff_base_sha=diff_base_sha)
    return None


class CliArgs(NamedTuple):
    event_name: str
    event_path: str
    github_output: str


def parse_cli(argv: Sequence[str] | None = None) -> CliArgs:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--event-name", default=_env.get(EnvKey.GITHUB_EVENT_NAME, ""))
    parser.add_argument("--event-path", default=_env.get(EnvKey.GITHUB_EVENT_PATH, ""))
    parser.add_argument("--github-output", default=_env.get(EnvKey.GITHUB_OUTPUT, ""))
    raw = parser.parse_args(argv)
    return CliArgs(
        event_name=raw.event_name,
        event_path=raw.event_path,
        github_output=raw.github_output,
    )


# `changed` is read at call time; CI passes neither argument, so the real diff runs.
ChangedPathsForEvent = Callable[[str, str], Coroutine[object, object, list[str] | None]]


def main(
    argv: Sequence[str] | None = None,
    *,
    changed: ChangedPathsForEvent | None = None,
) -> int:
    args = parse_cli(argv)
    changed_paths = changed_paths_for_event if changed is None else changed
    event_text = (
        Path(args.event_path).read_text(encoding="utf-8")
        if args.event_path and Path(args.event_path).is_file()
        else ""
    )
    outputs = select(
        args.event_name,
        asyncio.run(changed_paths(args.event_name, event_text)),
    )
    if not args.github_output:
        raise SystemExit("--github-output (or GITHUB_OUTPUT) is required")
    with Path(args.github_output).open("a", encoding="utf-8") as destination:
        for line in outputs.output_lines():
            destination.write(f"{line}\n")
    print("CI path selection: " + ", ".join(outputs.output_lines()))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
