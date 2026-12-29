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
