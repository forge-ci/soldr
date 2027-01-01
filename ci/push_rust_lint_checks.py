"""The checks `ci/push_rust_lint.py` runs: Cargo scopes, one check, run order."""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import sys
from dataclasses import dataclass, replace
from enum import Enum
from pathlib import Path
from typing import assert_never

_ROOT = Path(__file__).resolve().parents[1]
for _p in (_ROOT / "src", _ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

from push_rust_lint_manifest import (  # noqa: E402  # pylint: disable=wrong-import-position
    LintTool,
    tool_wire,
)


class TargetSelection(Enum):
    """Cargo target selector for a Clippy or Dylint pass."""

    ALL_TARGETS = "all-targets"
    LIB_BINS = "lib-bins"
    LIB_ONLY = "lib"


class ClippyPass(Enum):
    """How a target's Clippy check runs next to its Dylint check."""

    SEPARATE = "separate"
    IN_DYLINT = "in-dylint"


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
    clippy_pass: ClippyPass = ClippyPass.SEPARATE

    @property
    def proves(self) -> tuple[LintTool, ...]:
        """The lint gates a success of this check proves, for every target."""
        match self.clippy_pass:
            case ClippyPass.IN_DYLINT:
                return (LintTool.CLIPPY, LintTool.DYLINT)
            case ClippyPass.SEPARATE:
                return (self.tool,)
            case _:
                assert_never(self.clippy_pass)

    # stringly: edge
    def label(self) -> str:
        return "+".join(tool_wire(tool) for tool in self.proves)


def check_cost_rank(check: RustLintCheck, host: str) -> int:
    """Lower runs earlier: the longest checks must not start last (soldr#4779).

    Before, every Clippy check queued ahead of every Dylint check, so the
    host Dylint (one of the two longest passes) began only after the cheap
    `-p soldr-platform` Clippy passes had taken the workers.
    """
    if check.target == host:
        return 0  # host --all-targets Clippy and the host Dylint
    if check.clippy_pass is ClippyPass.IN_DYLINT:
        # It replaces both passes, so it starts where the earlier one would.
        return min(
            check_cost_rank(
                replace(check, tool=tool, clippy_pass=ClippyPass.SEPARATE), host
            )
            for tool in check.proves
        )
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
