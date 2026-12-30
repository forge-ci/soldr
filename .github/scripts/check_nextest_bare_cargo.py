#!/usr/bin/env python3
"""Reject literal bare-Cargo process launches in Nextest integration sources."""

# pyright: strict

from __future__ import annotations

import re
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
PATTERN = r'Command\s*::\s*new\s*\(\s*"cargo"\s*\)'


def integration_test_roots(repo_root: Path = REPO_ROOT) -> tuple[Path, ...]:
    return tuple(sorted((repo_root / "crates").glob("*/tests")))


def ripgrep_bare_cargo(repo_root: Path = REPO_ROOT) -> tuple[str, ...]:
    pattern = re.compile(PATTERN)
    return tuple(
        f"{path}:{number}:{line}"
        for root in integration_test_roots(repo_root)
        for path in sorted(root.rglob("*.rs"))
        for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1)
        if pattern.search(line)
    )


def main() -> int:
    try:
        matches = ripgrep_bare_cargo()
    except (OSError, UnicodeError) as error:
        print(
            f"Nextest bare-Cargo guard could not scan integration tests: {error}",
            file=sys.stderr,
        )
        return 2
    if matches:
        print("Nextest bare-Cargo guard failed:", file=sys.stderr)
        for match in matches:
            print(f"  {match}", file=sys.stderr)
        print(
            "intentional nested Cargo must launch the CARGO environment capability",
            file=sys.stderr,
        )
        return 1
    print("Nextest bare-Cargo guard passed (found no literal launches)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
