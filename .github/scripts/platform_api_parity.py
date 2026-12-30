#!/usr/bin/env python3
"""soldr-platform public API is arch-invariant within each OS family (soldr#4779).

The orthogonal ./push Clippy matrix (ci/push_rust_lint.py) lints the full
workspace on one target per ABI axis and only `-p soldr-platform` on the rest.
That is sound only while soldr-platform's public API does not change with the
CPU architecture or C library inside an OS family: an aarch64-only `pub fn`, or
a `pub` signature that names `c_char` (u8 on aarch64 Linux, i8 elsewhere),
would compile for the platform-only targets while a caller in soldr-cli breaks
there unseen. Two rules close that gap:

1. No `pub` item may be gated on `target_arch`, `target_env`,
   `target_pointer_width` or `target_endian`. Private and `pub(crate)` items
   may branch (they are linted on every target by the `-p soldr-platform`
   passes).
2. No `pub` signature, field or alias may name an arch-varying C type
   (`c_char`, `c_long`, `c_ulong`) or any `libc::` type.

Usage: platform_api_parity.py [--root DIR]
"""

# pyright: strict

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path
from typing import NamedTuple

ARCH_CFG = re.compile(
    r"#\[\s*cfg\s*\(.*\b(target_arch|target_env|target_pointer_width|target_endian)\b"
)
PUBLIC = re.compile(r"^\s*pub\s")
ARCH_TYPES = re.compile(r"\b(c_char|c_long|c_ulong)\b|\blibc::")


# stringly: edge
def _ends_field_declaration(code: str, parts: list[str]) -> bool:
    return code.rstrip().endswith(",") and ":" in code and "fn " not in "".join(parts)


def _public_statement(lines: list[str], start: int) -> str:
    """The `pub` item text from `start` up to its first `{`, `;` or `,`."""
    parts: list[str] = []
    for line in lines[start : start + 40]:
        code = line.split("//", 1)[0]
        cut = min(
            (index for index in (code.find("{"), code.find(";")) if index >= 0),
            default=-1,
        )
        if cut >= 0:
            parts.append(code[:cut])
            break
        parts.append(code)
        if _ends_field_declaration(code, parts):
            break
    return " ".join(parts)


def check_source(path: str, text: str) -> list[str]:
    violations: list[str] = []
    lines = text.splitlines()
    for index, line in enumerate(lines):
        if ARCH_CFG.search(line):
            following = index + 1
            while following < len(lines) and lines[following].strip().startswith("#["):
                following += 1
            if following < len(lines) and PUBLIC.match(lines[following]):
                violations.append(
                    f"{path}:{following + 1}: public item gated on an arch/env cfg "
                    f"({line.strip()}); keep it private or make it arch-invariant"
                )
        if PUBLIC.match(line):
            statement = _public_statement(lines, index)
            hit = ARCH_TYPES.search(statement)
            if hit:
                violations.append(
                    f"{path}:{index + 1}: public API names arch-varying C type "
                    f"`{hit.group(0)}`"
                )
    return violations


def check_tree(root: Path) -> list[str]:
    source_root = root / "crates" / "soldr-platform" / "src"
    violations: list[str] = []
    for path in sorted(source_root.rglob("*.rs")):
        relative = path.relative_to(root).as_posix()
        violations.extend(check_source(relative, path.read_text(encoding="utf-8")))
    return violations


class CliArgs(NamedTuple):
    root: Path


def parse_cli(argv: list[str] | None = None) -> CliArgs:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument(
        "--root", type=Path, default=Path(__file__).resolve().parents[2]
    )
    raw = parser.parse_args(argv)
    return CliArgs(root=raw.root)


def main(argv: list[str] | None = None) -> int:
    args = parse_cli(argv)
    violations = check_tree(args.root)
    if violations:
        print("soldr-platform API parity: FAIL (soldr#4779)")
        for violation in violations:
            print(f"  - {violation}")
        return 1
    print("soldr-platform API parity: ok")
    return 0


if __name__ == "__main__":
    sys.exit(main())
