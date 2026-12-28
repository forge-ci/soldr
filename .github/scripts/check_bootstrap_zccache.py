"""Verify the CI bootstrap's actual embedded zccache against Cargo.toml (soldr#4443)."""

from __future__ import annotations

import json
import sys
import tomllib
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import TextIO


@dataclass(frozen=True)
class BootstrapCheckResult:
    ok: bool
    message: str


def workspace_zccache_requirement(manifest_path: Path) -> str:
    """Return the exact zccache version requirement from root Cargo.toml."""
    with manifest_path.open("rb") as manifest:
        data = tomllib.load(manifest)
    requirement = data["workspace"]["dependencies"]["zccache"]["version"]
    if not isinstance(requirement, str):
        raise ValueError(f"invalid zccache version requirement: {requirement!r}")
    return requirement


class _ZccacheBackend(Enum):
    EMBEDDED = "embedded"
    IN_PROCESS = "in-process"
    OTHER = "other"


# stringly: edge
def _parse_zccache_backend(raw: object) -> _ZccacheBackend:
    if raw == "embedded":
        return _ZccacheBackend.EMBEDDED
    if raw == "in-process":
        return _ZccacheBackend.IN_PROCESS
    return _ZccacheBackend.OTHER


def check_status_payload(manifest_path: Path, status: object) -> BootstrapCheckResult:
    """Compare a `soldr status --json` payload with the workspace zccache pin."""
    requirement = workspace_zccache_requirement(manifest_path)
    if not isinstance(status, dict):
        return BootstrapCheckResult(
            ok=False,
            message=f"Bootstrap status payload is not a JSON object; workspace requires {requirement}.",
        )
    actual = status.get("managed_zccache_version")
    zccache = status.get("zccache")
    backend = zccache.get("binary_source") if isinstance(zccache, dict) else None
    parsed_backend = _parse_zccache_backend(backend)
    if (
        parsed_backend not in (_ZccacheBackend.EMBEDDED, _ZccacheBackend.IN_PROCESS)
        or not isinstance(actual, str)
        or requirement != f"={actual}"
    ):
        return BootstrapCheckResult(
            ok=False,
            message=(
                f"Bootstrap embeds zccache {actual} (backend={backend!r}), "
                f"workspace requires {requirement}. "
                "Pin the bootstrap to a Soldr release that embeds the workspace version."
            ),
        )
    return BootstrapCheckResult(
        ok=True,
        message=f"Bootstrap and workspace both use zccache {actual}",
    )


def run(
    argv: list[str],
    *,
    stdin: TextIO = sys.stdin,
    stdout: TextIO = sys.stdout,
    stderr: TextIO = sys.stderr,
) -> int:
    """CLI entrypoint: `<manifest_path>` with `soldr status --json` on stdin."""
    if len(argv) != 2:
        print(
            "usage: check_bootstrap_zccache.py <Cargo.toml> < soldr-status.json",
            file=stderr,
        )
        return 2
    result = check_status_payload(Path(argv[1]), json.load(stdin))
    print(result.message, file=stdout if result.ok else stderr)
    return 0 if result.ok else 1


if __name__ == "__main__":
    raise SystemExit(run(sys.argv))
