"""One compiler pass for a target's Clippy and Dylint checks (soldr#6015).

The same rule as `fold_argv` in crates/soldr-cli/src/clippy_in_dylint.rs: both
checks cover the same packages on the same platform, and Clippy covers at least
the Cargo targets Dylint does. `soldr lint` joins the two steps it is asked for.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import sys
import tomllib
from collections.abc import Mapping
from dataclasses import replace
from pathlib import Path
from typing import cast

_ROOT = Path(__file__).resolve().parents[1]
for _p in (_ROOT / "src", _ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

from cross_dylint import (  # noqa: E402  # pylint: disable=wrong-import-position
    dylint_target_flags,
)
from push_rust_lint_checks import (  # noqa: E402  # pylint: disable=wrong-import-position
    ALL_TARGETS_SCOPE,
    LIB_BINS_SCOPE,
    ClippyPass,
    RustLintCheck,
)
from push_rust_lint_manifest import (  # noqa: E402  # pylint: disable=wrong-import-position
    LintTool,
    tool_wire,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position


# stringly: edge
# pyrighter: edge
def parse_clippy_pass(manifest: str) -> ClippyPass:
    """Read `clippy_in_dylint` from `[workspace.metadata.soldr.lint]`.

    Absent means one pass, as in soldr: this repository and its lint library
    always pin the same nightly.
    """
    table: object = tomllib.loads(manifest)
    for key in ("workspace", "metadata", "soldr", "lint", "clippy_in_dylint"):
        if not isinstance(table, dict):
            return ClippyPass.IN_DYLINT
        table = cast(Mapping[str, object], table).get(key)
    return ClippyPass.SEPARATE if table is False else ClippyPass.IN_DYLINT


def clippy_pass(root: Path) -> ClippyPass:
    """What the repository and the environment ask for."""
    if _env.flag(EnvKey.SOLDR_LINT_SEPARATE_CLIPPY):
        return ClippyPass.SEPARATE
    return parse_clippy_pass((root / "Cargo.toml").read_text(encoding="utf-8"))


# stringly: edge
def _shared_selection(
    clippy: RustLintCheck, dylint: RustLintCheck, root: Path
) -> tuple[str, ...] | None:
    """The one `soldr lint` scope that plans both checks, or None."""
    if clippy.scope == dylint.scope:
        return clippy.scope.to_cargo_args()
    if (
        clippy.scope == ALL_TARGETS_SCOPE
        and dylint.scope == LIB_BINS_SCOPE
        and set(dylint_target_flags(root)) == {"--lib", "--bins"}
    ):
        # With no target selector, Clippy takes every target and Dylint takes
        # `dylint_targets`. An explicit `--all-targets` would widen Dylint too.
        return ("--workspace",)
    return None


def _combine(
    clippy: RustLintCheck, dylint: RustLintCheck, host: str, root: Path
) -> RustLintCheck | None:
    if (
        clippy.tool is not LintTool.CLIPPY
        or dylint.tool is not LintTool.DYLINT
        or clippy.batch_targets != dylint.batch_targets
        or (not clippy.batch_targets and clippy.target != dylint.target)
    ):
        return None
    selection = _shared_selection(clippy, dylint, root)
    if selection is None:
        return None
    names = [tool_wire(tool) for tool in (LintTool.CLIPPY, LintTool.DYLINT)]
    argv = ["soldr", "lint", "rust", "--check", *selection]
    if clippy.target == host:
        for name in names:
            argv.extend(("--only", name))
        implicit = "--host-only" in clippy.command
        argv.extend(("--host-only",) if implicit else ("--target", host))
    else:
        argv.append("--cross-dylint")
        for target in clippy.batch_targets or (clippy.target,):
            argv.extend(("--target", target))
            for name in names:
                argv.extend(("--only", f"{name} --target {target}"))
    return replace(
        dylint,
        command=tuple(argv),
        scope=clippy.scope,
        clippy_pass=ClippyPass.IN_DYLINT,
    )


def combine_checks(
    checks: tuple[RustLintCheck, ...], host: str, root: Path
) -> tuple[RustLintCheck, ...]:
    """Replace each Clippy/Dylint pair that one compile can serve.

    The pair takes the earlier slot, which keeps the longest checks first.
    """
    if clippy_pass(root) is ClippyPass.SEPARATE:
        return checks
    slots: list[RustLintCheck | None] = list(checks)
    for index, clippy in enumerate(slots):
        if clippy is None:
            continue
        for other, dylint in enumerate(slots):
            if dylint is None:
                continue
            combined = _combine(clippy, dylint, host, root)
            if combined is not None:
                slots[index] = slots[other] = None
                slots[min(index, other)] = combined
                break
    return tuple(check for check in slots if check is not None)
