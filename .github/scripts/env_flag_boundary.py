#!/usr/bin/env python3
"""Keep environment-flag parsing inside soldr-core's env_flag (soldr#2740).

"Is this environment variable on?" has one definition:
`crates/soldr-core/src/core/env_flag.rs`. soldr#2740 found five hand-rolled
truthy parsers that disagreed with each other: `SOLDR_USE_SYSTEM_CMAKE=false`
*enabled* a switch, and `ZCCACHE_DISABLE=off` *disabled* the cache.

A hand-written workspace source file violates the boundary when it spells
an adjacent pair of the canonical on or off sets as a `|`-alternation (a
copied `match` arm or `matches!`). Detection is on the pipe because a test
that checks the contract legitimately lists every spelling in an array.

Known limit: a parser that never spells an alternation (soldr#2740's
`!v.is_empty() && v != "0"`) is not caught; that would mean flagging every
comparison against `"0"`.

This scan replaced the `ban_raw_env_flag` Dylint pre-expansion pass
(soldr#4776). It reads every `crates/**/*.rs` file, so integration tests,
examples and benches stay covered now that Dylint checks only `--lib --bins`.
"""

from __future__ import annotations

from dataclasses import dataclass
from pathlib import Path

SOURCE_ROOT = Path("crates")
# The definition site.
DEFINITION_SITE = "crates/soldr-core/src/core/env_flag.rs"
# soldr#2740: `PYO3_NO_PYTHON`-style detection matches
# `"1" | "true" | "yes" | "sysroot"` -- a tri-state whose third arm is a domain
# value, not a flag spelling. Routing it through `flag` would silently drop
# `sysroot`, so it stays hand-written. An entry here is a reviewed exception.
EXEMPT = frozenset({DEFINITION_SITE, "crates/soldr-cli/src/pyo3_detect.rs"})

# Adjacent pairs from the two canonical sets, whitespace removed. A partial
# copy (the soldr#2740 bug) contains at least one of them.
ON_PAIRS = ('"1"|"true"', '"true"|"yes"', '"yes"|"on"')
OFF_PAIRS = ('""|"0"', '"0"|"false"', '"false"|"no"', '"no"|"off"')


def strip_line_comments(source: str) -> str:
    """Drop `//` comments so prose naming the spellings does not count."""
    return "\n".join(line.split("//", 1)[0] for line in source.splitlines())


def hand_rolled_spelling_sets(source: str) -> list[str]:
    """Alternations that look like a copied flag parser."""
    compact = "".join(strip_line_comments(source).split())
    found: list[str] = []
    for label, pairs in (("on", ON_PAIRS), ("off", OFF_PAIRS)):
        hits = [pair for pair in pairs if pair in compact]
        if hits:
            found.append(
                f"{label}-spelling alternation {', '.join(hits)} written locally"
            )
    return found


def in_scope(path: Path) -> bool:
    """Every `crates/**.rs` file, except the definition site and exemptions."""
    text = path.as_posix()
    return text.endswith(".rs") and text not in EXEMPT


def boundary_sources() -> list[Path]:
    """Every hand-written workspace Rust source file, repo-relative."""
    return sorted(path for path in SOURCE_ROOT.glob("**/*.rs") if path.is_file())


@dataclass(frozen=True)
class BoundaryViolation:
    """Findings for one workspace file that parses an env flag outside env_flag."""

    path: str
    details: tuple[str, ...]


def violations() -> list[BoundaryViolation]:
    """One record per workspace file that parses a flag locally."""
    found: list[BoundaryViolation] = []
    for path in boundary_sources():
        if not in_scope(path):
            continue
        try:
            source = path.read_text(encoding="utf-8")
        except OSError:
            continue
        details = hand_rolled_spelling_sets(source)
        if details:
            found.append(
                BoundaryViolation(path=path.as_posix(), details=tuple(details))
            )
    return found


def main() -> int:
    found = violations()
    if found:
        print("env-flag boundary failed:")
        for violation in found:
            for detail in violation.details:
                print(
                    f"  {violation.path}: hand-rolled environment-flag parsing: {detail}. "
                    "Use `soldr_core::core::env_flag` -- `flag` for an owned "
                    "switch that defaults off, `!is_off_value(..)` for one that "
                    "defaults on, `foreign_flag` for a variable another project "
                    "defines (soldr#2740)"
                )
        return 1
    print("env-flag boundary: zero violations")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
