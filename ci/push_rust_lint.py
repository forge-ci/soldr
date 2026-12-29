"""Clippy and Dylint for the native host and every declared workspace target."""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import hashlib
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import tomllib
from collections.abc import Callable, Iterator, Mapping
from concurrent.futures import Future, ThreadPoolExecutor, as_completed
from contextlib import AbstractContextManager, nullcontext
from dataclasses import dataclass, replace
from enum import Enum
from pathlib import Path
from typing import assert_never, cast

_BOOT_ROOT = Path(__file__).resolve().parents[1]
for _p in (_BOOT_ROOT / "src", _BOOT_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    GitClient,
    GitError,
    Revision,
)
from crate_graph import (  # noqa: E402  # pylint: disable=wrong-import-position
    BaseRefConfig,
    changed_paths,
    resolve_push_before_sha,
)
from cross_dylint import (  # noqa: E402  # pylint: disable=wrong-import-position
    dylint_target_flags,
    reaches_rust_compile,
    skip_reason,
)
from lint_bootstrap_retention import (  # noqa: E402  # pylint: disable=wrong-import-position
    use_bootstrap_root,
)
from local_gate import (  # noqa: E402  # pylint: disable=wrong-import-position
    run_captured,
)
from push_rust_lint_manifest import (  # noqa: E402  # pylint: disable=wrong-import-position
    CanonicalHostTarget,
)
from push_rust_lint_manifest import (  # noqa: E402  # pylint: disable=wrong-import-position
    canonical_host_target_mode as _canonical_host_target_mode,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

ROOT = Path(__file__).resolve().parent.parent


@dataclass(frozen=True, order=True)
class SoldrVersion:
    major: int
    minor: int
    patch: int


# Target-scoped batch Clippy preparation shipped in soldr 0.9.67 (soldr#4577).
MIN_BATCH_PREP_VERSION = SoldrVersion(0, 9, 67)
_SOLDR_VERSION_RE = re.compile(r"\bsoldr\s+(\d+)\.(\d+)\.(\d+)(?![0-9])")

# Paths that implement or govern target-scoped batch preparation and lint
# dispatch. When a branch touches none of these and the installed `soldr`
# meets MIN_BATCH_PREP_VERSION, push_rust_lint reuses the installed `soldr`
# and ambient shared ~/.soldr cache instead of building ci-bootstrap (soldr#5022).
_SOURCE_SOLDR_PATH_PREFIXES = (
    "crates/soldr-cli-build/",
    "crates/soldr-cli/src/blessed_build/",
    "crates/soldr-cli/src/cargo_front_door/",
    "crates/soldr-cli/src/target_lifecycle/",
)
_SOURCE_SOLDR_EXACT_PATHS = frozenset(
    {
        "crates/soldr-cli/src/blessed_build.rs",
        "crates/soldr-cli/src/blessed_build_crt.rs",
        "crates/soldr-cli/src/blessed_build_xwin.rs",
        "crates/soldr-cli/src/cli_dispatch.rs",
        "crates/soldr-cli/src/lint_attest.rs",
        "crates/soldr-cli/src/lint_attest_plan.rs",
        "crates/soldr-cli/src/lint_cmd.rs",
        "crates/soldr-cli/src/lint_cmd_strategy.rs",
        "crates/soldr-cli/src/lint_memory.rs",
        "crates/soldr-cli/src/lint_steps.rs",
        "crates/soldr-cli/src/lint_steps_parallel.rs",
        "crates/soldr-cli/src/prepare_cmd.rs",
        "crates/soldr-cli/src/prepare_github_env.rs",
        "crates/soldr-cli/src/soldr_main_commands.rs",
        "crates/soldr-cli/src/soldr_main_dispatch.rs",
        "crates/soldr-cli/src/soldr_main_external.rs",
        "crates/soldr-cli/src/target_alias.rs",
        "crates/soldr-cli/src/target_lifecycle.rs",
        "crates/soldr-core/src/cargo_args.rs",
        "crates/soldr-core/src/core/env_family.rs",
        "crates/soldr-core/src/core/env_keys.rs",
    }
)


class LintTool(Enum):
    """Rust lint tool dispatched by `ci/push_rust_lint.py`."""

    CLIPPY = "clippy"
    DYLINT = "dylint"


class RustLintScope(Enum):
    """Typed Rust lint scope forwarded from `CiPlan` (GEN-043g)."""

    SKIP_NO_RUST = "skip_no_rust"
    HOST_ONLY = "host_only"
    FULL_CROSS = "full_cross"


# stringly: edge
def parse_rust_lint_scope(raw: str) -> RustLintScope | None:
    cleaned = raw.strip().lower()
    if not cleaned:
        return None
    for member in RustLintScope:
        if member.value == cleaned:
            return member
    raise ValueError(f"unknown rust lint scope: {raw!r}")


# stringly: edge
def _tool_wire(tool: LintTool) -> str:
    return tool.value


class TargetSelection(Enum):
    """Cargo target selector for a Clippy or Dylint pass."""

    ALL_TARGETS = "all-targets"
    LIB_BINS = "lib-bins"
    LIB_ONLY = "lib"


def canonical_host_target_mode(root: Path = ROOT) -> CanonicalHostTarget:
    return _canonical_host_target_mode(root)


@dataclass(frozen=True)
class CargoScope:
    """Structured Cargo package + target scope (soldr#5131).

    Makes soldr#5118-style duplicate `--lib`, `--workspace`, or `-p` flags
    unrepresentable by construction.
    """

    packages: tuple[str, ...]
    selection: TargetSelection

    def with_packages(self, *extra: str) -> CargoScope:
        """Return a scope including `extra` packages without duplicating flags."""
        merged = tuple(dict.fromkeys((*self.packages, *extra)))
        return CargoScope(packages=merged, selection=self.selection)

    def is_workspace(self) -> bool:
        return not self.packages

    # stringly: edge
    def to_cargo_args(self) -> tuple[str, ...]:
        pkg_args: tuple[str, ...] = (
            ("--workspace",)
            if not self.packages
            else tuple(arg for pkg in self.packages for arg in ("-p", pkg))
        )
        match self.selection:
            case TargetSelection.ALL_TARGETS:
                target_args: tuple[str, ...] = ("--all-targets",)
            case TargetSelection.LIB_BINS:
                target_args = ("--lib", "--bins")
            case TargetSelection.LIB_ONLY:
                target_args = ("--lib",)
            case _:
                assert_never(self.selection)
        return (*pkg_args, *target_args)

    # stringly: edge
    def batch_name(self) -> str:
        if not self.is_workspace():
            return "linux-batch-platform"
        match self.selection:
            case TargetSelection.ALL_TARGETS:
                return "linux-batch"
            case TargetSelection.LIB_BINS:
                return "linux-batch-lib-bins"
            case TargetSelection.LIB_ONLY:
                return "linux-batch-lib"
            case _:
                assert_never(self.selection)


ALL_TARGETS_SCOPE = CargoScope(packages=(), selection=TargetSelection.ALL_TARGETS)
LIB_BINS_SCOPE = CargoScope(packages=(), selection=TargetSelection.LIB_BINS)
PLATFORM_SCOPE = CargoScope(
    packages=("soldr-platform",), selection=TargetSelection.LIB_ONLY
)
PLATFORM_AND_KERNAL_API_SCOPE = PLATFORM_SCOPE.with_packages("kernal-api")


@dataclass(frozen=True)
class RustLintCheck:
    tool: LintTool
    target: str
    command: tuple[str, ...]
    batch_targets: tuple[str, ...] = ()
    scope: CargoScope = ALL_TARGETS_SCOPE


@dataclass(frozen=True)
class SelectedChecks:
    checks: tuple[RustLintCheck, ...]
    skip_note: str | None
    skipped_count: int


@dataclass(frozen=True)
class CheckEnvOverrides:
    cargo_target_dir: str | None
    cargo_build_jobs: str | None


@dataclass(frozen=True)
class RustLintResult:
    check: RustLintCheck
    returncode: int
    elapsed_secs: float
    output: str


LINUX_BATCHABLE = frozenset(
    {
        "x86_64-unknown-linux-gnu",
        "aarch64-unknown-linux-gnu",
        "x86_64-unknown-linux-musl",
        "aarch64-unknown-linux-musl",
    }
)

# soldr#4779: the orthogonal ./push Clippy matrix. Every crate outside
# soldr-platform is cfg-free (platform_cfg_boundary_ratchet.py), so the full
# workspace is linted on one target per ABI axis and the remaining targets
# lint only soldr-platform, whose public API is arch-invariant within each OS
# family (platform_api_parity.py). aarch64-unknown-linux-musl covers both the
# `c_char = u8` arch and the musl libc ABI in one full-workspace pass. A target
# missing from this table falls back to the full sweep, and
# SOLDR_PUSH_RUST_LINT_FULL=1 restores the full 9-target sweep.
ORTHOGONAL_CLIPPY_SCOPE: dict[str, CargoScope] = {
    "x86_64-unknown-linux-gnu": ALL_TARGETS_SCOPE,
    "x86_64-pc-windows-msvc": ALL_TARGETS_SCOPE,
    "aarch64-unknown-linux-musl": LIB_BINS_SCOPE,
    "aarch64-apple-darwin": LIB_BINS_SCOPE,
    "x86_64-pc-windows-gnu": LIB_BINS_SCOPE,
    "aarch64-unknown-linux-gnu": PLATFORM_SCOPE,
    "x86_64-unknown-linux-musl": PLATFORM_SCOPE,
    "x86_64-apple-darwin": PLATFORM_SCOPE,
    "aarch64-pc-windows-msvc": PLATFORM_SCOPE,
}


def full_sweep_requested() -> bool:
    return _env.flag(EnvKey.SOLDR_PUSH_RUST_LINT_FULL)


def clippy_scope(
    target: str, host: str, full: bool, changed: list[str] | None
) -> CargoScope:
    if full or target == host:
        return ALL_TARGETS_SCOPE
    scope = ORTHOGONAL_CLIPPY_SCOPE.get(target, ALL_TARGETS_SCOPE)
    if scope == PLATFORM_SCOPE and (
        changed is None
        or any(path.startswith("_vender/kernal-api/") for path in changed)
    ):
        # kernal-api carries its own target_arch/target_env cfgs; emit one
        # `--lib` because Cargo rejects repeated `--lib` flags (soldr#5118).
        return PLATFORM_SCOPE.with_packages("kernal-api")
    return scope


def dylint_scope(
    target: str,
    host: str,
    full: bool,
    changed: list[str] | None,
    workspace_scope: CargoScope | None = None,
) -> CargoScope:
    """Mirror ORTHOGONAL_CLIPPY_SCOPE for secondary-arch cross-target Dylint
    (soldr#5122): primary ABI targets lint the workspace (`--lib --bins`),
    while secondary architectures lint only `soldr-platform` (plus `kernal-api`
    when it changes or the diff is unknown)."""
    ws_scope = (
        workspace_scope
        if workspace_scope is not None
        else (
            ALL_TARGETS_SCOPE
            if "--all-targets" in dylint_target_flags()
            else LIB_BINS_SCOPE
        )
    )
    if full or target == host:
        return ws_scope
    scope = ORTHOGONAL_CLIPPY_SCOPE.get(target)
    if scope == PLATFORM_SCOPE:
        if changed is None or any(
            path.startswith("_vender/kernal-api/") for path in changed
        ):
            return PLATFORM_SCOPE.with_packages("kernal-api")
        return PLATFORM_SCOPE
    return ws_scope


def _clippy_commands(
    host: str,
    cross: tuple[str, ...],
    linux: tuple[str, ...],
    *,
    full: bool,
    changed: list[str] | None,
    explicit_host_target: bool = False,
) -> Iterator[RustLintCheck]:
    deny_warnings = ("--", "-D", "warnings")
    clippy = ("soldr", "cargo", _tool_wire(LintTool.CLIPPY))
    host_target_flags: tuple[str, ...] = (
        ("--target", host) if explicit_host_target else ()
    )
    yield RustLintCheck(
        LintTool.CLIPPY,
        host,
        (
            *clippy,
            *ALL_TARGETS_SCOPE.to_cargo_args(),
            *host_target_flags,
            *deny_warnings,
        ),
        scope=ALL_TARGETS_SCOPE,
    )
    # Linux targets batch only with targets that share their Clippy scope.
    groups: dict[CargoScope, list[str]] = {}
    for target in linux:
        groups.setdefault(clippy_scope(target, host, full, changed), []).append(target)
    batched: set[str] = set()
    for scope, members in groups.items():
        if len(members) > 1:
            # Start the shared DAG alongside the host and scalar checks.
            batch_flags = tuple(arg for t in members for arg in ("--target", t))
            yield RustLintCheck(
                LintTool.CLIPPY,
                scope.batch_name(),
                (*clippy, *scope.to_cargo_args(), *batch_flags, *deny_warnings),
                tuple(members),
                scope=scope,
            )
            batched.update(members)
    for target in cross:
        if target not in batched:
            scope = clippy_scope(target, host, full, changed)
            yield RustLintCheck(
                LintTool.CLIPPY,
                target,
                (*clippy, *scope.to_cargo_args(), "--target", target, *deny_warnings),
                scope=scope,
            )


def _dylint_commands(
    host: str,
    cross: tuple[str, ...],
    linux: tuple[str, ...],
    *,
    full: bool,
    changed: list[str] | None,
    explicit_host_target: bool = False,
) -> Iterator[RustLintCheck]:
    dylint_prefix = ("soldr", "cargo", _tool_wire(LintTool.DYLINT), "--all", "--")
    dylint_flags = dylint_target_flags()
    dylint_workspace_scope = (
        ALL_TARGETS_SCOPE if "--all-targets" in dylint_flags else LIB_BINS_SCOPE
    )
    host_target_flags: tuple[str, ...] = (
        ("--target", host) if explicit_host_target else ()
    )
    yield RustLintCheck(
        LintTool.DYLINT,
        host,
        (*dylint_prefix, *dylint_workspace_scope.to_cargo_args(), *host_target_flags),
        scope=dylint_workspace_scope,
    )
    # soldr#4779, #5122: Linux cross-target Dylint batches by scope so shared
    # proc-macros and build scripts compile once per scope group.
    dylint_groups: dict[CargoScope, list[str]] = {}
    for target in linux:
        dylint_groups.setdefault(
            dylint_scope(target, host, full, changed, dylint_workspace_scope), []
        ).append(target)
    dylint_batched: set[str] = set()
    for scope, members in dylint_groups.items():
        if len(members) > 1:
            batch_flags = tuple(
                arg for target in members for arg in ("--target", target)
            )
            name = (
                "linux-batch"
                if scope == dylint_workspace_scope
                else "linux-batch-platform"
            )
            yield RustLintCheck(
                LintTool.DYLINT,
                name,
                (*dylint_prefix, *scope.to_cargo_args(), *batch_flags),
                tuple(members),
                scope=scope,
            )
            dylint_batched.update(members)
    for target in cross:
        if target not in dylint_batched:
            scope = dylint_scope(target, host, full, changed, dylint_workspace_scope)
            yield RustLintCheck(
                LintTool.DYLINT,
                target,
                (*dylint_prefix, *scope.to_cargo_args(), "--target", target),
                scope=scope,
            )


def rust_lint_commands(
    targets: list[str],
    host: str,
    *,
    full: bool = True,
    changed: list[str] | None = None,
    explicit_host_target: bool | None = None,
) -> Iterator[RustLintCheck]:
    if explicit_host_target is None:
        explicit_host_target = (
            canonical_host_target_mode() is CanonicalHostTarget.EXPLICIT_HOST
        )
    cross = tuple(dict.fromkeys(target for target in targets if target != host))
    # The other SDKs use per-architecture process globals and PATH shims.
    linux = tuple(
        target
        for target in cross
        if host.endswith(("-unknown-linux-gnu", "-unknown-linux-musl"))
        and target in LINUX_BATCHABLE
    )
    yield from _clippy_commands(
        host,
        cross,
        linux,
        full=full,
        changed=changed,
        explicit_host_target=explicit_host_target,
    )
    yield from _dylint_commands(
        host,
        cross,
        linux,
        full=full,
        changed=changed,
        explicit_host_target=explicit_host_target,
    )


def check_cost_rank(check: RustLintCheck, host: str) -> int:
    """Lower runs earlier: the longest checks must not start last (soldr#4779).

    Before, every Clippy check queued ahead of every Dylint check, so the
    host Dylint (one of the two longest passes) began only after the cheap
    `-p soldr-platform` Clippy passes had taken the workers.
    """
    if check.target == host:
        return 0  # host --all-targets Clippy and the host Dylint
    match check.tool:
        case LintTool.DYLINT:
            match check.scope.selection:
                case (
                    TargetSelection.ALL_TARGETS
                    | TargetSelection.LIB_BINS
                    | TargetSelection.LIB_ONLY
                ):
                    return 2 if check.scope.is_workspace() else 4
                case _:
                    assert_never(check.scope.selection)
        case LintTool.CLIPPY:
            match check.scope.selection:
                case TargetSelection.ALL_TARGETS:
                    return 1  # e.g. x86_64-pc-windows-msvc, full workspace + tests
                case TargetSelection.LIB_BINS:
                    return 3  # --lib --bins full-workspace passes
                case TargetSelection.LIB_ONLY:
                    return 3 if check.scope.is_workspace() else 4
                case _:
                    assert_never(check.scope.selection)
        case _:
            assert_never(check.tool)


def longest_first(
    checks: tuple[RustLintCheck, ...], host: str
) -> tuple[RustLintCheck, ...]:
    return tuple(sorted(checks, key=lambda check: check_cost_rank(check, host)))


def _without_cross_dylint(
    checks: tuple[RustLintCheck, ...],
    host: str,
    note: str,
    *,
    extra: RustLintCheck | None = None,
) -> SelectedChecks:
    selected = tuple(
        c for c in checks if not (c.tool is LintTool.DYLINT and c.target != host)
    )
    skipped = len(checks) - len(selected)
    if extra is not None:
        selected = (*selected, extra)
    return SelectedChecks(
        checks=selected,
        skip_note=note,
        skipped_count=skipped,
    )


VENDORED_ZCCACHE_MANIFEST = Path("_vender/zccache/Cargo.toml")
VENDORED_ZCCACHE_TARGET = "vendored-zccache"
_VENDORED_ZCCACHE_TRIGGER_PREFIXES = (
    "_vender/zccache/",
    "dylints/soldr_dylints/",
)


def vendored_zccache_dylint_check(
    root: Path,
    changed: list[str] | None,
    *,
    force: bool = False,
) -> RustLintCheck | None:
    """Return a Dylint check enforcing `soldr_dylints` (`ban_std_pathbuf`) over
    `_vender/zccache` while `_vender/zccache/Cargo.toml` exists (soldr#5839).

    Self-retires automatically once `_vender/zccache` is unvendored. Uses
    `soldr_dylints` (`nightly-2026-11-13`) with `--path` (which bypasses
    `_vender/zccache`'s own `[workspace.metadata.dylint]` metadata) to avoid
    dual-nightly drift against `_vender/zccache/dylints/rust-toolchain.toml`.
    """
    if not (root / VENDORED_ZCCACHE_MANIFEST).is_file():
        return None
    if (
        not force
        and changed is not None
        and not any(
            path.replace("\\", "/").startswith(_VENDORED_ZCCACHE_TRIGGER_PREFIXES)
            for path in changed
        )
    ):
        return None
    return RustLintCheck(
        LintTool.DYLINT,
        VENDORED_ZCCACHE_TARGET,
        (
            "soldr",
            "cargo",
            _tool_wire(LintTool.DYLINT),
            "--path",
            "dylints/soldr_dylints",
            "--manifest-path",
            VENDORED_ZCCACHE_MANIFEST.as_posix(),
            "--",
            "--workspace",
            "--lib",
            "--bins",
        ),
        scope=LIB_BINS_SCOPE,
    )


def select_checks(
    targets: list[str],
    host: str,
    root: Path,
    changed: list[str] | None,
    *,
    lint_scope: RustLintScope | None = None,
) -> SelectedChecks:
    """Filter redundant cross-target Dylint passes on proof (soldr#3787, #4519).

    Host Clippy, all cross-target Clippy passes, and host Dylint always run
    unless `CiPlan` / diff proves no change reaches a Rust compile. When
    `_vender/zccache/Cargo.toml` exists and `_vender/zccache/**` or
    `dylints/soldr_dylints/**` changed (or diff is unknown), also run
    `soldr_dylints` (`ban_std_pathbuf`) against `_vender/zccache` (soldr#5839).
    """
    checks = tuple(
        rust_lint_commands(
            targets,
            host,
            full=full_sweep_requested(),
            changed=changed,
            explicit_host_target=(
                canonical_host_target_mode(root) is CanonicalHostTarget.EXPLICIT_HOST
            ),
        )
    )
    checks = longest_first(checks, host)
    vendored_check = vendored_zccache_dylint_check(root, changed)
    final_checks = (*checks, vendored_check) if vendored_check else checks
    if _env.flag(EnvKey.SOLDR_PUSH_RUST_LINT_NO_SKIP):
        return SelectedChecks(checks=final_checks, skip_note=None, skipped_count=0)
    if lint_scope is RustLintScope.SKIP_NO_RUST:
        return SelectedChecks(
            checks=(),
            skip_note=(
                "rust lint: SKIPPED (CiPlan rust_lint_scope=skip_no_rust) -- "
                "no change reaches a Rust compile"
            ),
            skipped_count=len(final_checks),
        )
    if lint_scope is RustLintScope.FULL_CROSS:
        return SelectedChecks(checks=final_checks, skip_note=None, skipped_count=0)
    if lint_scope is RustLintScope.HOST_ONLY:
        return _without_cross_dylint(
            checks,
            host,
            "cross dylint: SKIPPED (CiPlan rust_lint_scope=host_only) -- "
            "platform-cfg boundary keeps touched crates target-independent",
            extra=vendored_check,
        )
    if not reaches_rust_compile(changed):
        return SelectedChecks(
            checks=(),
            skip_note=(
                "rust lint: SKIPPED (soldr#4570) -- no change reaches a Rust compile "
                "(workflows, docs, Python tests or the ci-lint pin only)"
            ),
            skipped_count=len(checks),
        )
    reason = skip_reason(root, changed)
    if reason is None:
        return SelectedChecks(checks=final_checks, skip_note=None, skipped_count=0)
    return _without_cross_dylint(checks, host, reason, extra=vendored_check)


_CGROUP_ROOT = Path("/sys/fs/cgroup")
_PROC_SELF_CGROUP = Path("/proc/self/cgroup")
_PROC_SELF_MOUNTINFO = Path("/proc/self/mountinfo")
_DYLINT_BASE_MEMORY_BYTES = 6 * 1024**3
_DYLINT_STEP_MEMORY_BYTES = 5 * 1024**3


# stringly: edge
def _parse_cgroup_v2_rel_path(membership: str) -> str | None:
    for line in membership.splitlines():
        parts = line.split(":", 2)
        if len(parts) == 3 and parts[0] == "0" and parts[1] == "":
            return parts[2].strip()
    return None


def _controlling_cgroup_v2_dir() -> Path | None:
    """Resolve this process's controlling cgroup-v2 directory on Linux."""
    try:
        membership = _PROC_SELF_CGROUP.read_text(encoding="utf-8", errors="ignore")
        mountinfo = _PROC_SELF_MOUNTINFO.read_text(encoding="utf-8", errors="ignore")
    except OSError:
        return _CGROUP_ROOT if _CGROUP_ROOT.is_dir() else None
    rel_path = _parse_cgroup_v2_rel_path(membership)
    mount_point: Path | None = None
    mount_root = "/"
    for line in mountinfo.splitlines():
        before, sep, after = line.partition(" - ")
        if not sep:
            continue
        after_parts = after.split()
        before_parts = before.split()
        if after_parts[:1] == ["cgroup2"] and len(before_parts) >= 5:
            mount_root = before_parts[3]
            mount_point = Path(before_parts[4])
            break
    if mount_point is None:
        return _CGROUP_ROOT if _CGROUP_ROOT.is_dir() else None
    if not rel_path or rel_path == "/":
        return mount_point
    trimmed = rel_path
    if mount_root != "/" and trimmed.startswith(mount_root):
        trimmed = trimmed[len(mount_root) :]
    candidate = mount_point / trimmed.lstrip("/")
    return candidate if candidate.is_dir() else mount_point


# stringly: edge
def _parse_cgroup_cpu_max(raw: str) -> int | None:
    """Parse Linux cgroup v2 `cpu.max` (`<quota> <period>`) into whole CPUs."""
    parts = raw.strip().split()
    if len(parts) < 2 or parts[0] == "max":
        return None
    if not parts[0].isdigit() or not parts[1].isdigit():
        return None
    quota = int(parts[0])
    period = int(parts[1])
    if quota <= 0 or period <= 0:
        return None
    return max(1, quota // period)


def _cgroup_cpu_quota_cpus(cgroup_dir: Path | None = None) -> int | None:
    root = cgroup_dir if cgroup_dir is not None else _controlling_cgroup_v2_dir()
    if root is None:
        return None
    cpu_max = root / "cpu.max"
    try:
        return _parse_cgroup_cpu_max(cpu_max.read_text(encoding="utf-8"))
    except OSError:
        return None


# stringly: edge
def _parse_cgroup_limit_bytes(raw: str) -> int | None:
    cleaned = raw.strip()
    if not cleaned or cleaned == "max" or not cleaned.isdigit():
        return None
    return int(cleaned)


def _cgroup_available_memory_bytes(cgroup_dir: Path | None = None) -> int | None:
    """Return remaining cgroup v2 memory headroom, or None when unbounded."""
    root = cgroup_dir if cgroup_dir is not None else _controlling_cgroup_v2_dir()
    if root is None:
        return None
    try:
        limit = _parse_cgroup_limit_bytes(
            (root / "memory.max").read_text(encoding="utf-8")
        )
        if limit is None:
            return None
        raw_cur = (root / "memory.current").read_text(encoding="utf-8").strip()
        if not raw_cur.isdigit():
            return None
        return max(0, limit - int(raw_cur))
    except OSError:
        return None


def _effective_cpu_count() -> int:
    """Host CPU count clamped by Linux cgroup v2 CPU quota when present."""
    raw = os.cpu_count() or 4
    quota = _cgroup_cpu_quota_cpus()
    if quota is not None:
        return max(1, min(raw, quota))
    return raw


def _available_memory_bytes() -> int | None:
    """Read Linux MemAvailable clamped by cgroup v2 memory headroom (soldr#4778, #5798)."""
    host_avail: int | None = None
    meminfo = Path("/proc/meminfo")
    if meminfo.is_file():
        for line in meminfo.read_text(encoding="utf-8", errors="ignore").splitlines():
            if line.startswith("MemAvailable:"):
                parts = line.split()
                if len(parts) >= 2 and parts[1].isdigit():
                    host_avail = int(parts[1]) * 1024
                    break
    cgroup_avail = _cgroup_available_memory_bytes()
    if host_avail is not None and cgroup_avail is not None:
        return min(host_avail, cgroup_avail)
    return cgroup_avail if cgroup_avail is not None else host_avail


def resolve_parallelism(check_count: int) -> int:
    if check_count <= 1:
        return max(check_count, 1)
    raw = _env.get(EnvKey.SOLDR_LINT_PARALLELISM, "").strip()
    if raw.isdigit() and int(raw) > 0:
        return min(int(raw), check_count)
    cpus = _effective_cpu_count()
    if cpus < 4:
        return 1
    # soldr#4778, #5798: bound concurrent Cargo processes by available memory
    # (4 GiB/worker) and effective cgroup CPU quota (4 CPUs/Cargo) so 16-vCPU
    # CI containers do not launch 16 concurrent Cargo stampedes (67% CFS
    # throttling), while 64-vCPU hosts keep full fan-out.
    available = _available_memory_bytes()
    mem_cap = max(1, available // (4 * 1024**3)) if available is not None else 2
    cpu_cap = max(2, cpus // 4)
    return max(1, min(check_count, mem_cap, cpu_cap))


def resolve_dylint_concurrency(
    *,
    workers: int,
    cpus: int,
    available_memory_bytes: int | None,
) -> int:
    """Bound simultaneous Dylint checks (mirroring `lint_memory.rs`, soldr#5798)."""
    workers = max(1, workers)
    cpu_cap = max(1, cpus // 8)
    if available_memory_bytes is None:
        mem_cap = 1
    else:
        usable = max(0, available_memory_bytes - _DYLINT_BASE_MEMORY_BYTES)
        mem_cap = max(1, usable // _DYLINT_STEP_MEMORY_BYTES)
    return max(1, min(workers, cpu_cap, mem_cap))


def check_env_overrides(
    check: RustLintCheck,
    host: str,
    base_target_dir: Path,
    workers: int,
    has_explicit_build_jobs: bool,
) -> CheckEnvOverrides:
    """Compute disjoint CARGO_TARGET_DIR without slicing CARGO_BUILD_JOBS
    (soldr#4778: soldr-daemon IPC admission governs compiler concurrency)."""
    _ = (workers, has_explicit_build_jobs)
    target_dir = (
        str(
            base_target_dir
            / "lint-targets"
            / f"{_tool_wire(check.tool)}-{check.target}"
        )
        if check.target != host
        else None
    )
    return CheckEnvOverrides(
        cargo_target_dir=target_dir,
        cargo_build_jobs=None,
    )


_GIB = 1024**3
_ESTIMATED_CROSS_TARGET_DIR_BYTES = 3 * _GIB
_WORKSPACE_DISK_HEADROOM_BYTES = 2 * _GIB
_AMPLE_DISK_BYTES = 128 * _GIB
_HIGH_VCPU_THRESHOLD = 16
_CI_MAX_CROSS_TARGETS = 2
_DEFAULT_MAX_CROSS_TARGETS = 3


@dataclass(frozen=True)
class CrossTargetConcurrencyPolicy:
    """Typed thresholds for cross-target directory concurrency (soldr#5558)."""

    estimated_dir_bytes: int = _ESTIMATED_CROSS_TARGET_DIR_BYTES
    disk_headroom_bytes: int = _WORKSPACE_DISK_HEADROOM_BYTES
    ample_ci_disk_bytes: int = _AMPLE_DISK_BYTES
    high_vcpu_threshold: int = _HIGH_VCPU_THRESHOLD
    ci_max_cross_targets: int = _CI_MAX_CROSS_TARGETS
    default_max_cross_targets: int = _DEFAULT_MAX_CROSS_TARGETS


DEFAULT_CROSS_TARGET_POLICY = CrossTargetConcurrencyPolicy()


@dataclass(frozen=True)
class CrossTargetConcurrencyInput:
    """Eagerly parsed hardware & env snapshot for cross-target concurrency (soldr#5479)."""

    workers: int
    cpu_count: int
    available_disk_bytes: int | None
    is_ci: bool
    is_forge_dell: bool
    explicit: int | None = None

    @classmethod
    def from_environment(
        cls,
        workers: int,
        base_target_dir: Path,
        env: Mapping[str, str] | None = None,
    ) -> CrossTargetConcurrencyInput:
        raw = (
            env.get(EnvKey.SOLDR_LINT_MAX_CROSS_TARGETS.value, "")
            if env is not None
            else _env.get(EnvKey.SOLDR_LINT_MAX_CROSS_TARGETS, "")
        ).strip()
        explicit = int(raw) if raw.isdigit() and int(raw) > 0 else None
        is_forge_dell = (
            _env.flag(EnvKey.FORGE_CI, env)
            or _env.flag(EnvKey.SOLDR_REMOTE_GATE, env)
            or _env.flag(EnvKey.SOLDR_FORGE_WORKER_BUILD, env)
        )
        return cls(
            workers=workers,
            cpu_count=_effective_cpu_count(),
            available_disk_bytes=_available_disk_bytes(base_target_dir),
            is_ci=_is_ci_env(env),
            is_forge_dell=is_forge_dell,
            explicit=explicit,
        )


def _is_ci_env(env: Mapping[str, str] | None = None) -> bool:
    return _env.flag(EnvKey.CI, env)


def prune_lint_targets_enabled(env: Mapping[str, str] | None = None) -> bool:
    """True when completed `target/lint-targets/<tool>-<target>` dirs should be
    deleted immediately on check exit (soldr#5122).

    Defaults ON when `CI=true` so CI runners stay bounded; defaults OFF locally
    to preserve warm incremental cross-target dirs. Always overridable via
    `SOLDR_LINT_PRUNE_TARGETS=0|1`.
    """
    raw = (
        env.get(EnvKey.SOLDR_LINT_PRUNE_TARGETS.value, "")
        if env is not None
        else _env.get(EnvKey.SOLDR_LINT_PRUNE_TARGETS, "")
    ).strip()
    if _env.flag_value(raw):
        return True
    if _env.is_off_value(raw):
        return False
    return _is_ci_env(env)


def _available_disk_bytes(path: Path) -> int | None:
    probe = path
    while not probe.exists():
        parent = probe.parent
        if parent == probe:
            return None
        probe = parent
    try:
        return shutil.disk_usage(probe).free
    except OSError:
        return None


def compute_cross_target_concurrency_from_input(
    inp: CrossTargetConcurrencyInput,
    policy: CrossTargetConcurrencyPolicy = DEFAULT_CROSS_TARGET_POLICY,
) -> int:
    """Pure concurrency bound for simultaneous disjoint `target/lint-targets/*`
    directories (soldr#5122, soldr#5338, soldr#5479, soldr#5558).

    Forge Dell hosts (whose `@soldr-gates` volume enforces a 96 GiB
    `DISK_LIMIT`) and high-vCPU (>=16) workstations let
    `disk_cap = (available - 2 GiB) // 3 GiB` and `workers` govern directly
    whenever free space is known instead of gating on a 128 GiB cliff. Small
    hosted CI runners still require >=128 GiB free to lift the 2-target cap.
    """
    workers = max(1, inp.workers)
    if inp.explicit is not None and inp.explicit > 0:
        return max(1, min(inp.explicit, workers))
    has_disk_probe = inp.available_disk_bytes is not None
    ample_ci_disk = (
        inp.available_disk_bytes is not None
        and inp.available_disk_bytes >= policy.ample_ci_disk_bytes
    )
    high_vcpu = inp.cpu_count >= policy.high_vcpu_threshold
    if has_disk_probe and (
        inp.is_forge_dell or high_vcpu or (inp.is_ci and ample_ci_disk)
    ):
        policy_cap = workers
    elif inp.is_ci:
        policy_cap = policy.ci_max_cross_targets
    else:
        policy_cap = policy.default_max_cross_targets
    if inp.available_disk_bytes is None:
        disk_cap = policy_cap
    else:
        usable = max(0, inp.available_disk_bytes - policy.disk_headroom_bytes)
        disk_cap = max(1, usable // max(1, policy.estimated_dir_bytes))
    return max(1, min(workers, policy_cap, disk_cap))


def compute_cross_target_concurrency(
    *,
    workers: int,
    available_disk_bytes: int | None,
    is_ci: bool,
    explicit: int | None,
    cpu_count: int = 4,
    is_forge_dell: bool = False,
) -> int:
    """Bound simultaneous disjoint `target/lint-targets/*` directories
    (soldr#5122, soldr#5479) so tmpfs/disk usage stays bounded while high-vCPU
    and high-disk Dells run cross targets in parallel."""
    return compute_cross_target_concurrency_from_input(
        CrossTargetConcurrencyInput(
            workers=workers,
            cpu_count=cpu_count,
            available_disk_bytes=available_disk_bytes,
            is_ci=is_ci,
            is_forge_dell=is_forge_dell,
            explicit=explicit,
        )
    )


def resolve_cross_target_concurrency(
    workers: int,
    base_target_dir: Path,
    env: Mapping[str, str] | None = None,
) -> int:
    return compute_cross_target_concurrency_from_input(
        CrossTargetConcurrencyInput.from_environment(workers, base_target_dir, env)
    )


def _prune_ephemeral_target_dir(
    base_target_dir: Path,
    target_dir: Path,
    print_lock: threading.Lock,
) -> None:
    lint_targets_root = base_target_dir / "lint-targets"
    if target_dir.parent != lint_targets_root:
        return
    try:
        shutil.rmtree(target_dir)
    except FileNotFoundError:
        return
    except OSError as exc:
        with print_lock:
            print(
                f"push_rust_lint: warning: failed to prune {target_dir}: {exc}",
                flush=True,
            )


def _execute_check(
    check: RustLintCheck,
    overrides: CheckEnvOverrides,
    base_env: dict[str, str],
    cancel: threading.Event,
    print_lock: threading.Lock,
) -> RustLintResult:
    if cancel.is_set():
        return RustLintResult(check, 0, 0.0, "")
    tool_name = _tool_wire(check.tool)
    with print_lock:
        print(f"{tool_name} {check.target}: starting", flush=True)
    start = time.monotonic()
    env_values: dict[EnvKey, str] = {}
    if overrides.cargo_target_dir is not None:
        env_values[EnvKey.CARGO_TARGET_DIR] = overrides.cargo_target_dir
    if overrides.cargo_build_jobs is not None:
        env_values[EnvKey.CARGO_BUILD_JOBS] = overrides.cargo_build_jobs
    child = _env.child_env(base_env, values=env_values)
    # File-backed capture avoids pipe deadlocks (zackees/ci.yml PY-003).
    with tempfile.TemporaryFile() as out:
        status = subprocess.run(
            check.command,
            env=_env.child_env(child),
            stdout=out,
            stderr=subprocess.STDOUT,
            check=False,
        ).returncode
        out.seek(0)
        text = out.read().decode("utf-8", errors="replace")
    elapsed = time.monotonic() - start
    if status:
        cancel.set()
    with print_lock:
        if status and check.batch_targets:
            print(
                f"{tool_name.capitalize()} unproven: {', '.join(check.batch_targets)}",
                flush=True,
            )
        if status and text:
            sys.stdout.write(text)
            if not text.endswith("\n"):
                sys.stdout.write("\n")
        print(
            f"{tool_name} {check.target}: exit {status} in {elapsed:.2f}s",
            flush=True,
        )
    return RustLintResult(check, status, elapsed, text)


def _run_one(
    check: RustLintCheck,
    host: str,
    base_target_dir: Path,
    workers: int,
    base_env: dict[str, str],
    cancel: threading.Event,
    print_lock: threading.Lock,
    cross_target_sem: threading.BoundedSemaphore | None = None,
    dylint_sem: threading.BoundedSemaphore | None = None,
) -> RustLintResult:
    if cancel.is_set():
        return RustLintResult(check, 0, 0.0, "")
    overrides = check_env_overrides(
        check,
        host,
        base_target_dir,
        workers,
        bool(base_env.get("CARGO_BUILD_JOBS")),
    )
    ephemeral_dir = (
        Path(overrides.cargo_target_dir)
        if overrides.cargo_target_dir is not None
        else None
    )
    prune_targets = ephemeral_dir is not None and prune_lint_targets_enabled(base_env)
    acquired_dylint = False
    acquired_sem = False
    if check.tool is LintTool.DYLINT and dylint_sem is not None:
        dylint_sem.acquire()
        acquired_dylint = True
    try:
        if ephemeral_dir is not None and cross_target_sem is not None:
            cross_target_sem.acquire()
            acquired_sem = True
        if cancel.is_set():
            return RustLintResult(check, 0, 0.0, "")
        return _execute_check(check, overrides, base_env, cancel, print_lock)
    finally:
        # soldr#5122: delete ephemeral target/lint-targets/<tool>-<target>
        # BEFORE releasing the cross-target slot so peak dirs stay <= cap.
        if prune_targets and ephemeral_dir is not None:
            _prune_ephemeral_target_dir(base_target_dir, ephemeral_dir, print_lock)
        if acquired_sem and cross_target_sem is not None:
            cross_target_sem.release()
        if acquired_dylint and dylint_sem is not None:
            dylint_sem.release()


_PREPARE_SOLDR_BIN = "soldr"


def _prepare_target(target: str, print_lock: threading.Lock) -> int:
    try:
        result = run_captured([_PREPARE_SOLDR_BIN, "prepare", "--target", target])
        status, output = result.returncode, result.output
    except OSError as error:
        status, output = 1, str(error)
    if status:
        with print_lock:
            print(f"SDK preparation failed for {target}:\n{output}", flush=True)
    return status


@dataclass(frozen=True)
class _PendingCheck:
    check: RustLintCheck
    deps: tuple[str, ...]


@dataclass(frozen=True)
class _DrainResult:
    pending: list[_PendingCheck]
    first_failure: int


def _check_prep_deps(check: RustLintCheck, host: str) -> tuple[str, ...]:
    if check.target == VENDORED_ZCCACHE_TARGET:
        return ()
    return tuple(t for t in (check.batch_targets or (check.target,)) if t != host)


def _drain_ready_checks(
    pending: list[_PendingCheck],
    prep_status: dict[str, int],
    cancel: threading.Event,
    print_lock: threading.Lock,
    submit_fn: Callable[[RustLintCheck], Future[RustLintResult]],
    running: list[Future[RustLintResult]],
) -> _DrainResult:
    still_pending: list[_PendingCheck] = []
    first_failure = 0
    for item in pending:
        if not all(dep in prep_status for dep in item.deps):
            still_pending.append(item)
            continue
        failed_status = next(
            (prep_status[dep] for dep in item.deps if prep_status[dep]), 0
        )
        if failed_status:
            first_failure = first_failure or failed_status
            with print_lock:
                print(
                    f"{_tool_wire(item.check.tool)} {item.check.target}: SDK preparation failed",
                    flush=True,
                )
        elif not cancel.is_set():
            running.append(submit_fn(item.check))
    return _DrainResult(still_pending, first_failure)


def _run_checks(checks: tuple[RustLintCheck, ...], host: str) -> int:
    workers = resolve_parallelism(len(checks))
    base_target_raw = _env.get(EnvKey.CARGO_TARGET_DIR, "").strip()
    base_target_dir = (
        Path(base_target_raw) if base_target_raw else Path.cwd() / "target"
    )
    base_env = _env.snapshot()
    max_cross_targets = resolve_cross_target_concurrency(
        workers, base_target_dir, base_env
    )
    max_dylint = resolve_dylint_concurrency(
        workers=workers,
        cpus=_effective_cpu_count(),
        available_memory_bytes=_available_memory_bytes(),
    )
    prune_targets = prune_lint_targets_enabled(base_env)
    cross_target_sem = threading.BoundedSemaphore(max_cross_targets)
    dylint_sem = threading.BoundedSemaphore(max_dylint)
    cancel = threading.Event()
    print_lock = threading.Lock()
    offline = _env.flag(EnvKey.CARGO_NET_OFFLINE, base_env)
    prep_targets: list[str] = list(
        dict.fromkeys(
            target for check in checks for target in _check_prep_deps(check, host)
        )
    )
    print(
        f"push_rust_lint: running {len(checks)} check(s) with concurrency={workers}, "
        f"max_cross_targets={max_cross_targets}, max_dylint={max_dylint}, "
        f"prune_targets={prune_targets}",
        flush=True,
    )
    first_failure = 0
    with (
        ThreadPoolExecutor(max_workers=max(1, len(prep_targets))) as prep_pool,
        ThreadPoolExecutor(max_workers=workers) as check_pool,
    ):

        def submit(check: RustLintCheck) -> Future[RustLintResult]:
            return check_pool.submit(
                _run_one,
                check,
                host,
                base_target_dir,
                workers,
                base_env,
                cancel,
                print_lock,
                cross_target_sem,
                dylint_sem,
            )

        if offline or not prep_targets:
            running = [submit(check) for check in checks]
        else:
            all_items = [
                _PendingCheck(check, _check_prep_deps(check, host)) for check in checks
            ]
            running = [submit(item.check) for item in all_items if not item.deps]
            pending = [item for item in all_items if item.deps]
            prep_status: dict[str, int] = {}
            preparations = {
                prep_pool.submit(_prepare_target, target, print_lock): target
                for target in prep_targets
            }
            for future in as_completed(preparations):
                prep_status[preparations[future]] = future.result()
                drained = _drain_ready_checks(
                    pending, prep_status, cancel, print_lock, submit, running
                )
                pending = drained.pending
                first_failure = first_failure or drained.first_failure
        for check_future in as_completed(running):
            result = check_future.result()
            first_failure = first_failure or result.returncode
    return first_failure


def parse_soldr_version(output: str) -> SoldrVersion | None:
    """Extract the (major, minor, patch) version from `soldr --version` output."""
    match = _SOLDR_VERSION_RE.search(output)
    if match is None:
        return None
    return SoldrVersion(int(match.group(1)), int(match.group(2)), int(match.group(3)))


@dataclass(frozen=True)
class SourceSoldrInput:
    """Eagerly parsed inputs deciding whether `_source_soldr` bootstrap is required."""

    has_batched_checks: bool
    installed_version: SoldrVersion | None
    changed_paths: tuple[str, ...] | None
    hosted_source_soldr: bool = False


def installed_soldr_version() -> SoldrVersion | None:
    """Query `soldr --version` and parse the installed version, or None."""
    try:
        result = run_captured(["soldr", "--version"])
    except OSError:
        return None
    if result.returncode != 0:
        return None
    return parse_soldr_version(result.output)


def installed_soldr_supports_batch_prep() -> bool:
    """True when the installed `soldr` supports target-scoped batch Clippy prep."""
    version = installed_soldr_version()
    return version is not None and version >= MIN_BATCH_PREP_VERSION


def changes_require_source_soldr(changed: list[str] | None) -> bool:
    """True unless the diff proves no batch-prep/lint-dispatch code changed."""
    if changed is None:
        return True
    for path in changed:
        normalized = path.replace("\\", "/")
        if normalized in _SOURCE_SOLDR_EXACT_PATHS or normalized.startswith(
            _SOURCE_SOLDR_PATH_PREFIXES
        ):
            return True
    return False


def should_build_source_soldr(inp: SourceSoldrInput) -> bool:
    """Pure decision: build `_source_soldr` only when strictly necessary (soldr#5479)."""
    if inp.hosted_source_soldr or not inp.has_batched_checks:
        return False
    if inp.installed_version is None or inp.installed_version < MIN_BATCH_PREP_VERSION:
        return True
    if inp.changed_paths is None:
        return True
    return changes_require_source_soldr(list(inp.changed_paths))


def needs_source_soldr(
    checks: tuple[RustLintCheck, ...],
    changed: list[str] | None,
) -> bool:
    """Whether lint checks must bootstrap a source-built `soldr` binary."""
    has_batched = any(check.batch_targets for check in checks)
    if not has_batched:
        return False
    installed_version = (
        MIN_BATCH_PREP_VERSION if installed_soldr_supports_batch_prep() else None
    )
    return should_build_source_soldr(
        SourceSoldrInput(
            has_batched_checks=has_batched,
            installed_version=installed_version,
            changed_paths=tuple(changed) if changed is not None else None,
            hosted_source_soldr=False,
        )
    )


def _git_common_dir(repo_root: Path) -> Path | None:
    """Resolve the canonical git common-dir shared across linked worktrees."""
    try:
        resolved = GitClient.for_attestation(repo_root).git_common_dir(absolute=False)
    except OSError:
        return None
    return resolved if resolved is not None and resolved.is_dir() else None


# stringly: edge
def _is_win32_platform() -> bool:
    return sys.platform == "win32"


def _bootstrap_cache_base(env: Mapping[str, str]) -> Path:
    xdg = env.get("XDG_CACHE_HOME", "").strip()
    if xdg:
        return Path(xdg)
    if _is_win32_platform():
        local_app_data = env.get("LOCALAPPDATA", "").strip()
        if local_app_data:
            return Path(local_app_data)
    home = env.get("HOME", "").strip()
    if home:
        return Path(home) / ".cache"
    return Path.home() / ".cache"


def isolated_cache_root(
    env: Mapping[str, str],
    base_target_dir: Path,
    repo_root: Path = ROOT,
) -> Path | None:
    """Shared bootstrap SOLDR_CACHE_DIR for source-built soldr, or None if caller set one.

    Keyed by the git common-dir so sibling linked worktrees share one zccache
    store and daemon while still staying isolated from ~/.soldr (soldr#4757,
    soldr#5022).
    """
    if env.get("SOLDR_CACHE_DIR", "").strip():
        return None
    common_dir = _git_common_dir(repo_root)
    if common_dir is not None:
        key = os.path.normcase(str(common_dir)).encode("utf-8")
        digest = hashlib.sha256(key).hexdigest()[:16]
        return _bootstrap_cache_base(env) / "soldr-lint-bootstrap" / digest
    return base_target_dir / "lint-targets" / "soldr-root"


def _source_soldr(host: str, target_dir: Path) -> Path:
    # A published Soldr may predate target-scoped preparation for batches.
    subprocess.run(
        [
            "soldr",
            "cargo",
            "build",
            "--locked",
            "-p",
            "soldr-cli",
            "--bin",
            "soldr",
            "--profile",
            "ci-bootstrap",
            "--target",
            host,
            "--target-dir",
            str(target_dir),
        ],
        check=True,
    )
    return target_dir / host / "ci-bootstrap" / "soldr"


def hosted_source_soldr() -> bool:
    return _env.flag(EnvKey.SOLDR_HOSTED_LINT_ATTESTATION) or _env.flag(
        EnvKey.SOLDR_SIGNED_MAIN_LINT
    )


def _declared_targets(manifest_path: Path) -> list[str]:
    manifest = tomllib.loads(manifest_path.read_text(encoding="utf-8"))
    workspace = cast(Mapping[str, object], manifest["workspace"])
    metadata = cast(Mapping[str, object], workspace["metadata"])
    soldr_meta = cast(Mapping[str, object], metadata["soldr"])
    raw_targets = soldr_meta["targets"]
    if not isinstance(raw_targets, list):
        raise ValueError("Cargo.toml workspace.metadata.soldr.targets must be a list")
    targets: list[str] = []
    for item in cast(list[object], raw_targets):
        if not isinstance(item, str):
            raise ValueError("Cargo.toml target entry must be a string")
        targets.append(item)
    return targets


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--base-ref",
        default=None,
        help="git base ref or commit SHA used to compute changed paths (soldr#5798)",
    )
    parser.add_argument(
        "--rust-lint-scope",
        default="",
        choices=("", "skip_no_rust", "host_only", "full_cross"),
        help="typed Rust lint scope forwarded from CiPlan (GEN-043g)",
    )
    parser.add_argument(
        "--vendored-zccache",
        action="store_true",
        help="run soldr_dylints against _vender/zccache only (soldr#5839)",
    )
    return parser


def _resolve_effective_base_ref(explicit: str | None) -> str | None:
    cleaned = explicit.strip() if explicit else ""
    if cleaned:
        return cleaned
    if (
        _env.flag(EnvKey.SOLDR_SIGNED_MAIN_LINT)
        and not _env.get(EnvKey.BASE_SHA, "").strip()
    ):
        if before := resolve_push_before_sha(ROOT):
            return before
        try:
            return GitClient.for_attestation(ROOT).rev_parse(Revision("HEAD^"))
        except (GitError, OSError):
            return None
    return None


def _resolve_changed_paths(root: Path, base_ref: str | None) -> list[str] | None:
    if base_ref is not None:
        cfg = replace(BaseRefConfig.from_env(), explicit_base=base_ref)
        return changed_paths(root, config=cfg)
    return changed_paths(root)


def run_rust_lint(argv: list[str] | None = None) -> int:
    parsed = _build_parser().parse_args(argv if argv is not None else [])
    base_ref = _resolve_effective_base_ref(cast(str | None, parsed.base_ref))
    lint_scope = parse_rust_lint_scope(cast(str, parsed.rust_lint_scope))
    vendored_only = cast(bool, parsed.vendored_zccache)
    targets = _declared_targets(Path("Cargo.toml"))
    host_info = run_captured(["soldr", "rustc", "-vV"])
    if host_info.returncode:
        raise ValueError(host_info.output.strip())
    host = next(
        (
            line[6:]
            for line in host_info.output.splitlines()
            if line.startswith("host: ")
        ),
        "",
    )
    if not host:
        raise ValueError("Soldr rustc did not report a host target")
    if vendored_only:
        check = vendored_zccache_dylint_check(ROOT, None, force=True)
        if check is None:
            print(
                "push_rust_lint: _vender/zccache/Cargo.toml absent; skipping vendored zccache dylint",
                flush=True,
            )
            return 0
        return _run_checks((check,), host)
    changed = _resolve_changed_paths(ROOT, base_ref)
    if base_ref is not None:
        changed_count = "unknown" if changed is None else str(len(changed))
        print(
            f"push_rust_lint: base_ref={base_ref[:12]} changed={changed_count}",
            flush=True,
        )
    plan = (
        select_checks(targets, host, ROOT, changed)
        if lint_scope is None
        else select_checks(targets, host, ROOT, changed, lint_scope=lint_scope)
    )
    if plan.skip_note is not None and plan.skipped_count:
        print(
            f"{plan.skip_note} [skipped {plan.skipped_count} check(s)]",
            flush=True,
        )
    if not plan.checks:
        return 0
    checks = plan.checks
    base_target_dir = Path(
        _env.get(EnvKey.CARGO_TARGET_DIR, "").strip() or "target"
    ).resolve()
    global _PREPARE_SOLDR_BIN
    _PREPARE_SOLDR_BIN = "soldr"  # pyright: ignore[reportConstantRedefinition]
    cache_root_use: AbstractContextManager[None] = nullcontext()
    # Hosted lint already built and handed off to the checkout executable.
    # A second build profile would introduce another daemon image on the same
    # job cache root, which has a single owner across daemon generations.
    if not hosted_source_soldr() and needs_source_soldr(checks, changed):
        source = _source_soldr(host, base_target_dir / "lint-targets" / "bootstrap")
        soldr_bin = str(source)
        _PREPARE_SOLDR_BIN = soldr_bin  # pyright: ignore[reportConstantRedefinition]
        # soldr#4757 / soldr#5022: the source-built soldr must never claim the
        # user's ~/.soldr (one daemon owns a root at a time; a different build
        # there locks out installed soldr builds mid-build). Share one
        # common-dir-keyed bootstrap root across sibling worktrees unless the
        # caller chose SOLDR_CACHE_DIR, and never stop the ambient daemon/broker.
        isolated = isolated_cache_root(_env.snapshot(), base_target_dir, ROOT)
        if isolated is not None:
            isolated.mkdir(parents=True, exist_ok=True)
            # soldr#5167: hold the root for the run and prune stale siblings.
            cache_root_use = use_bootstrap_root(isolated, _git_common_dir(ROOT))
            _env.set_value(EnvKey.SOLDR_CACHE_DIR, str(isolated))
        checks = tuple(
            replace(check, command=(soldr_bin, *check.command[1:])) for check in checks
        )
    with cache_root_use:
        return _run_checks(checks, host)


if __name__ == "__main__":
    raise SystemExit(run_rust_lint(sys.argv[1:]))
