"""Generate ``src/soldr/_env_keys.py`` from ``docs/env.json`` (soldr#4856).

``docs/env.json`` is exported by the Rust registry (``soldr env list
--schema``), so the Python ``EnvKey`` enum and the Rust one share a single
source of truth.

Usage:
    python ci/gen_env_keys_py.py          # rewrite the module
    python ci/gen_env_keys_py.py --check  # exit 1 when it is stale
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path
from typing import NamedTuple

REPO = Path(__file__).resolve().parents[1]
REGISTRY = REPO / "docs" / "env.json"
MODULE = REPO / "src" / "soldr" / "_env_keys.py"

HEADER = '''"""Typed environment keys, generated from docs/env.json -- do not edit.

Regenerate with ``python ci/gen_env_keys_py.py`` after changing the Rust
registry (``crates/soldr-core/src/core/env_keys.rs``) and ``docs/env.json``.
"""

# pyright: strict

from enum import Enum


class EnvKey(Enum):
    """Every registered environment variable; the value is its exact name."""

'''


# Black's limit for this repository (pyproject.toml); members past it are
# emitted in Black's parenthesized form so formatting never rewrites the file.
LINE_LENGTH = 88


def member(name: str) -> str:
    # Actions keeps hyphens in INPUT_* names. Preserve them in the value.
    identifier = name.replace("-", "_")
    line = f'    {identifier} = "{name}"'
    if len(line) <= LINE_LENGTH:
        return line
    return f'    {identifier} = (\n        "{name}"\n    )'


def python_spellable(name: str) -> bool:
    """A class-body attribute with a leading ``__`` (name-mangled, e.g.
    cargo-llvm-cov's ``__CARGO_LLVM_COV_*``) or non-identifier characters
    (e.g. Windows ``ProgramFiles(x86)``) cannot be an EnvKey member. Those
    stay Rust-only; Python code never reads them."""
    return not name.startswith("__") and name.replace("-", "_").isidentifier()


def render(registry: dict) -> str:
    names = sorted(
        key["name"] for key in registry["keys"] if python_spellable(key["name"])
    )
    if len({name.replace("-", "_") for name in names}) != len(names):
        raise ValueError("environment names collide as Python symbols")
    return HEADER + "\n".join(member(name) for name in names) + "\n"


class _CliArgs(NamedTuple):
    check: bool


def parse_cli_args(parser: argparse.ArgumentParser, argv: list[str] | None) -> _CliArgs:
    raw = parser.parse_args(argv)
    return _CliArgs(check=raw.check)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument(
        "--check", action="store_true", help="fail when the module is stale"
    )
    args = parse_cli_args(parser, argv)
    rendered = render(json.loads(REGISTRY.read_text(encoding="utf-8")))
    if args.check:
        current = MODULE.read_text(encoding="utf-8") if MODULE.exists() else ""
        if current != rendered:
            print(
                f"{MODULE.relative_to(REPO)} is stale; run python ci/gen_env_keys_py.py",
                file=sys.stderr,
            )
            return 1
        return 0
    MODULE.write_text(rendered, encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
