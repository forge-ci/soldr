"""Manifest helpers for `ci/push_rust_lint.py` (soldr#5766)."""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import tomllib
from enum import Enum
from pathlib import Path
from typing import cast


class CanonicalHostTarget(Enum):
    """Host `--target` policy from `[workspace.metadata.soldr.cargo]` (soldr#5766)."""

    IMPLICIT = "implicit"
    EXPLICIT_HOST = "explicit-host"


# pyrighter: edge
def parse_canonical_host_target_mode(manifest_text: str) -> CanonicalHostTarget:
    """Parse `[workspace.metadata.soldr.cargo].target` from Cargo.toml text."""
    try:
        parsed_raw = cast(object, tomllib.loads(manifest_text))
    except tomllib.TOMLDecodeError:
        return CanonicalHostTarget.IMPLICIT
    if not isinstance(parsed_raw, dict):
        return CanonicalHostTarget.IMPLICIT
    cursor = cast(dict[object, object], parsed_raw)
    for key in ("workspace", "metadata", "soldr", "cargo"):
        nested = cursor.get(key)
        if not isinstance(nested, dict):
            return CanonicalHostTarget.IMPLICIT
        cursor = cast(dict[object, object], nested)
    raw = cursor.get("target")
    if not isinstance(raw, str):
        return CanonicalHostTarget.IMPLICIT
    try:
        return CanonicalHostTarget(raw)
    except ValueError:
        return CanonicalHostTarget.IMPLICIT


def canonical_host_target_mode(root: Path) -> CanonicalHostTarget:
    """Return the workspace's configured host `--target` policy."""
    manifest = root / "Cargo.toml"
    if not manifest.is_file():
        return CanonicalHostTarget.IMPLICIT
    return parse_canonical_host_target_mode(manifest.read_text(encoding="utf-8"))


class LintTool(Enum):
    """Rust lint tool dispatched by `ci/push_rust_lint.py`."""

    CLIPPY = "clippy"
    DYLINT = "dylint"


# stringly: edge
def tool_wire(tool: LintTool) -> str:
    return tool.value


def lint_command(
    tool: LintTool,
    scope: tuple[str, ...],
    targets: tuple[str, ...],
    *,
    host: bool = False,
) -> tuple[str, ...]:
    """Select only the planned checks. A cross --target alone also runs host checks."""
    name = tool_wire(tool)
    argv = ["soldr", "lint", "rust", "--check", *scope]
    if host:
        argv.extend(("--only", name))
        argv.extend(("--target", targets[0]) if targets else ("--host-only",))
    else:
        if tool is LintTool.DYLINT:
            argv.append("--cross-dylint")
        for target in targets:
            argv.extend(("--target", target, "--only", f"{name} --target {target}"))
    return tuple(argv)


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
        "crates/soldr-cli/src/clippy_in_dylint.rs",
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
