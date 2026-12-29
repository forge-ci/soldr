"""Shared release-artifact naming rules.

The release workflow stages, verifies, and describes the same executable set in
separate scripts.  Keep target-specific filename rules here so a new target ABI
cannot make one release gate look for a different artifact than the others.
"""

# pyright: strict

from __future__ import annotations

import json
import sys
from collections.abc import Mapping
from enum import Enum
from pathlib import Path
from typing import cast

_BOOT_ROOT = Path(__file__).resolve().parents[2]
for _p in (_BOOT_ROOT / "src", _BOOT_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
from _tools.targets import (  # noqa: E402  # pylint: disable=wrong-import-position
    try_parse_target_triple,
)


class RunnerOs(Enum):
    """GitHub Actions `RUNNER_OS` closed-set values."""

    LINUX = "Linux"
    MACOS = "macOS"
    WINDOWS = "Windows"
    OTHER = "other"


# stringly: edge
def parse_runner_os(raw: str) -> RunnerOs:
    for member in RunnerOs:
        if member is not RunnerOs.OTHER and member.value == raw:
            return member
    return RunnerOs.OTHER


def binary_suffix(target: str) -> str:
    """Return the executable suffix used by a release target."""
    parsed = try_parse_target_triple(target)
    if parsed is not None:
        return parsed.exe_suffix
    return ".exe" if "-pc-windows-" in target else ""


def runner_binary_suffix(runner_os: str) -> str:
    """Return the executable suffix required by a CI runner operating system."""
    return ".exe" if parse_runner_os(runner_os) is RunnerOs.WINDOWS else ""


def normalized_release_version(version: str) -> str:
    """Normalize the v-prefixed release version used by release workflows."""
    return version.removeprefix("v")


def version_json_status(output: str, expected_version: str) -> str | None:
    """Classify the stable JSON version contract shared by release smoke gates."""
    if not output.strip():
        return "empty"
    try:
        payload: object = json.loads(output)
    except json.JSONDecodeError:
        return "invalid"
    if (
        not isinstance(payload, Mapping)
        or cast(Mapping[str, object], payload).get("soldr_version") != expected_version
    ):
        return "mismatch"
    return None
