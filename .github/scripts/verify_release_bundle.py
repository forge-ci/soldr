#!/usr/bin/env python3
"""Run a portability ratchet over every executable in a release bundle.

A Soldr release archive ships four executables, not just ``soldr``: the daemon,
crgx, and cargo-chef are staged beside it.  Each target-specific portability
gate must inspect all four, or a prebuilt support binary can drift beyond its
published compatibility promise unnoticed.

This collects the staged files and delegates to the established per-format
verifiers.  Extracted from auto-release.yml for soldr#2469 step 2.2.

Usage (CI):
    python3 .github/scripts/verify_release_bundle.py \
        --target x86_64-unknown-linux-musl --check static
"""

# pyright: strict

from __future__ import annotations

import argparse
import subprocess
import sys
from enum import Enum
from pathlib import Path
from typing import NamedTuple, Protocol

_SCRIPT_DIR = str(Path(__file__).resolve().parent)
if _SCRIPT_DIR not in sys.path:
    sys.path.insert(0, _SCRIPT_DIR)

from release_artifacts import (  # noqa: E402  # pylint: disable=wrong-import-position
    binary_suffix,
)

BINARY_STEMS = ("soldr", "soldr-daemon", "crgx", "cargo-chef")
CHECKS = ("windows-imports", "macos-min-version", "static", "glibc-baseline")
SCRIPT_DIR = Path(__file__).parent


class BundleVerificationError(RuntimeError):
    """The staged package has no binaries for a portability verifier to inspect."""


def bundled_binaries(package_dir: Path, target: str) -> list[Path]:
    """Return existing top-level release executables in stable bundle order."""
    suffix = binary_suffix(target)
    binaries = [package_dir / f"{stem}{suffix}" for stem in BINARY_STEMS]
    present = [path for path in binaries if path.is_file()]
    if present:
        return present
    if package_dir.is_dir():
        listing = "\n".join(f"  {path.name}" for path in sorted(package_dir.iterdir()))
    else:
        listing = f"  {package_dir} does not exist"
    raise BundleVerificationError(
        f"no bundled binaries found in {package_dir} to verify; contents:\n{listing or '  (empty)'}"
    )


class _BundleCheck(Enum):
    WINDOWS_IMPORTS = "windows-imports"
    MACOS_MIN_VERSION = "macos-min-version"
    STATIC = "static"
    GLIBC_BASELINE = "glibc-baseline"


# stringly: edge
def _parse_bundle_check(raw: str) -> _BundleCheck:
    for member in _BundleCheck:
        if member.value == raw:
            return member
    raise BundleVerificationError(f"unknown bundle check: {raw}")


_CHECK_SCRIPTS: dict[_BundleCheck, str] = {
    _BundleCheck.WINDOWS_IMPORTS: "verify_windows_imports.py",
    _BundleCheck.MACOS_MIN_VERSION: "verify_macos_min_version.py",
    _BundleCheck.STATIC: "verify_static_link.py",
    _BundleCheck.GLIBC_BASELINE: "verify_glibc_baseline.py",
}


def checker_command(
    check: str, target: str, binaries: list[Path], max_glibc: str
) -> list[str]:
    """Build the exact established verifier command for one portability gate."""
    parsed = _parse_bundle_check(check)
    command = [sys.executable, str(SCRIPT_DIR / _CHECK_SCRIPTS[parsed])]
    if parsed is _BundleCheck.MACOS_MIN_VERSION:
        command.extend(["--target", target])
    elif parsed is _BundleCheck.GLIBC_BASELINE:
        command.extend(["--max-glibc", max_glibc])
    return [*command, *(str(binary) for binary in binaries)]


class RunChecker(Protocol):
    """`subprocess.run` as the checker is launched: the result is not used."""

    def __call__(self, command: list[str], /, *, check: bool) -> object: ...


def verify_bundle(
    check: str,
    target: str,
    package_dir: Path,
    max_glibc: str,
    *,
    run: RunChecker = subprocess.run,
) -> None:
    binaries = bundled_binaries(package_dir, target)
    print(f"verifying {check} for: {', '.join(path.name for path in binaries)}")
    run(checker_command(check, target, binaries, max_glibc), check=True)


class CliArgs(NamedTuple):
    target: str
    check: str
    package_dir: Path
    max_glibc: str


def parse_cli(argv: list[str] | None = None) -> CliArgs:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", required=True)
    parser.add_argument("--check", required=True, choices=CHECKS)
    parser.add_argument("--package-dir", type=Path, default=Path("dist/package"))
    parser.add_argument("--max-glibc", default="2.39")
    raw = parser.parse_args(argv)
    return CliArgs(
        target=raw.target,
        check=raw.check,
        package_dir=raw.package_dir,
        max_glibc=raw.max_glibc,
    )


def main(argv: list[str] | None = None) -> int:
    args = parse_cli(argv)
    try:
        verify_bundle(args.check, args.target, args.package_dir, args.max_glibc)
    except (OSError, subprocess.CalledProcessError, BundleVerificationError) as error:
        print(str(error), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
