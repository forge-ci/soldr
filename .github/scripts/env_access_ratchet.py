#!/usr/bin/env python3
"""Ratchet: raw environment access may only shrink (ENV-002 candidate).

forge-ci/ci.yml#647 / #651 bans raw-string environment access: every read or
write goes through a typed key. soldr's typed registry is
`soldr_core::core::env::EnvKey` (soldr#4200). soldr#4856 migrates the rest of
the tree onto it; this check stops the debt from growing while that happens.

## What is counted

* **Rust** (`*.rs`, after masking comments and string literals):
  `env::var(`, `env::var_os(`, `env::vars(`, `env::vars_os(`,
  `env::set_var(`, `env::remove_var(` (with or without a `std::` prefix), and
  the child-environment builders `.env(`, `.envs(`, `.env_remove(`,
  `.env_clear(`. Typed calls (`EnvKey::X.get_os()`, `cmd.env_key(..)`,
  `cmd.env_remove_key(..)`) are not counted.
* **Python** (`*.py`, AST): `os.environ`, `os.getenv`, `os.putenv`,
  `os.unsetenv`, the same names imported from `os`, and `env=` keyword
  arguments.

The count is lexical and overcounts (a `.env(` on a non-`Command` type
counts). That is fine for a ratchet: the number only has to be comparable
between the merge base and HEAD of the same file.

## Ratchet semantics

For every Rust or Python file the branch added, modified or renamed (rename
detection maps a moved file to its old path), the count at HEAD must not
exceed the count at the merge base; a new file starts from zero. Shrinking
always passes. No baseline file is kept: the merge base is the baseline, as
in `loc_ratchet.py`.

The typed adapters themselves (`ADAPTERS`) are exempt: they are where raw
access is supposed to live.

Usage:
    env_access_ratchet.py --base-ref origin/main [--base-sha SHA]
    env_access_ratchet.py --list   # per-file inventory, exit 0
"""

from __future__ import annotations

import argparse
import ast
import re
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path, PurePosixPath

_SCRIPT_DIR = Path(__file__).resolve().parent
if str(_SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPT_DIR))

from loc_ratchet import (  # noqa: E402  # pylint: disable=wrong-import-position
    NoMergeBase,
    resolve_base,
)
from platform_cfg_boundary_ratchet import (  # noqa: E402  # pylint: disable=wrong-import-position
    mask_comments_and_strings,
)

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "src"))
# pylint: disable-next=wrong-import-position
from soldr._process import (  # noqa: E402 -- source-relative bootstrap precedes this import
    run_captured,
)

ADAPTERS = frozenset(
    {
        "crates/soldr-core/src/core/env.rs",
        "crates/soldr-core/src/core/env_family.rs",
        "src/soldr/_env.py",
        "crates/soldr-core/src/core/env_flag.rs",
    }
)
EXCLUDED_DIR_NAMES = {"_vender", "target", ".venv"}

RUST_PROCESS_ENV_RE = re.compile(
    r"\benv\s*::\s*(?:var|var_os|vars|vars_os|set_var|remove_var)\s*\("
)
RUST_CHILD_ENV_RE = re.compile(r"\.\s*(?:env|envs|env_remove|env_clear)\s*\(")
PY_OS_ENV_NAMES = frozenset({"environ", "getenv", "putenv", "unsetenv"})


def rust_count(source: str) -> int:
    masked = mask_comments_and_strings(source)
    return len(RUST_PROCESS_ENV_RE.findall(masked)) + len(
        RUST_CHILD_ENV_RE.findall(masked)
    )


def python_count(source: str) -> int:
    try:
        tree = ast.parse(source)
    except (SyntaxError, ValueError):
        return 0
    imported: set[str] = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.ImportFrom) and node.module == "os":
            for alias in node.names:
                if alias.name in PY_OS_ENV_NAMES:
                    imported.add(alias.asname or alias.name)
    count = 0
    for node in ast.walk(tree):
        if (
            isinstance(node, ast.Attribute)
            and node.attr in PY_OS_ENV_NAMES
            and isinstance(node.value, ast.Name)
            and node.value.id == "os"
        ):
            count += 1
        elif (
            isinstance(node, ast.Name)
            and node.id in imported
            and isinstance(node.ctx, ast.Load)
        ):
            count += 1
        elif isinstance(node, ast.keyword) and node.arg == "env":
            count += 1
    return count


def count(path: str, source: str | None) -> int:
    if source is None or path in ADAPTERS:
        return 0
    suffix = PurePosixPath(path).suffix
    if suffix == ".rs":
        return rust_count(source)
    if suffix == ".py":
        return python_count(source)
    return 0


def is_scanned(path: str) -> bool:
    posix = PurePosixPath(path)
    if posix.suffix not in (".rs", ".py"):
        return False
    return not any(part in EXCLUDED_DIR_NAMES for part in posix.parts[:-1])


@dataclass(frozen=True)
class Growth:
    path: str
    base_path: str | None
    before: int
    after: int

    def describe(self) -> str:
        origin = (
            "" if self.base_path in (None, self.path) else f" (from {self.base_path})"
        )
        return (
            f"{self.path}{origin}: raw env access {self.before} -> {self.after}. "
            "Use EnvKey (`EnvKey::X.get_os()`, `.get::<T>()`, `cmd.env_key(..)`, "
            "`cmd.env_remove_key(..)`) instead."
        )


@dataclass(frozen=True)
class ChangedFile:
    """A changed file: head path and the base path it came from (None if new)."""

    path: str
    base_path: str | None


@dataclass(frozen=True)
class Evaluation:
    """Growth found plus how many changed files were checked."""

    growth: list[Growth]
    checked: int


@dataclass(frozen=True)
class InventoryRow:
    """One file and its raw env-access site count."""

    path: str
    count: int


def _run(args: list[str]) -> str:
    return run_captured(args, check=True, capture_output=True, text=True).stdout


def changed_files(base: str) -> list[ChangedFile]:
    """Every added/modified/renamed file, with its base path when it has one."""
    raw = _run(
        ["git", "diff", "--name-status", "-M", "--diff-filter=AMR", base, "HEAD"]
    )
    pairs: list[ChangedFile] = []
    for line in raw.splitlines():
        fields = line.split("\t")
        status = fields[0]
        if status.startswith("R") and len(fields) == 3:
            pairs.append(ChangedFile(fields[2], fields[1]))
        elif status == "A" and len(fields) == 2:
            pairs.append(ChangedFile(fields[1], None))
        elif status == "M" and len(fields) == 2:
            pairs.append(ChangedFile(fields[1], fields[1]))
    return sorted(
        (pair for pair in pairs if is_scanned(pair.path)),
        key=lambda pair: (pair.path, pair.base_path or ""),
    )


def read_worktree(path: str) -> str | None:
    try:
        return Path(path).read_bytes().decode("utf-8", errors="replace")
    except OSError:
        return None


def read_at_ref(ref: str, path: str) -> str | None:
    try:
        blob = run_captured(
            ["git", "show", f"{ref}:{path}"], check=True, capture_output=True
        ).stdout
    except subprocess.CalledProcessError:
        return None
    return blob.decode("utf-8", errors="replace")


def evaluate(base_ref: str, base_sha: str | None = None) -> Evaluation:
    base = resolve_base(base_ref, base_sha)
    growth: list[Growth] = []
    files = changed_files(base)
    for changed in files:
        path, base_path = changed.path, changed.base_path
        after = count(path, read_worktree(path))
        before = (
            0 if base_path is None else count(base_path, read_at_ref(base, base_path))
        )
        if after > before:
            growth.append(Growth(path, base_path, before, after))
    return Evaluation(growth, len(files))


def inventory() -> list[InventoryRow]:
    tracked = _run(["git", "ls-files"]).splitlines()
    rows: list[InventoryRow] = []
    for path in tracked:
        if not is_scanned(path):
            continue
        found = count(path, read_worktree(path))
        if found:
            rows.append(InventoryRow(path, found))
    rows.sort(key=lambda row: (-row.count, row.path))
    return rows


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--base-ref", default="origin/main")
    parser.add_argument("--base-sha", default=None)
    parser.add_argument("--list", dest="list_all", action="store_true")
    args = parser.parse_args(argv)

    if args.list_all:
        rows = inventory()
        print(
            f"env_access_ratchet: {sum(row.count for row in rows)} raw sites in {len(rows)} files"
        )
        for row in rows:
            print(f"  {row.count:5d} {row.path}")
        return 0

    try:
        result = evaluate(args.base_ref, args.base_sha)
    except NoMergeBase:
        print(
            f"env_access_ratchet: skipped — no merge base with {args.base_ref} "
            "(shallow checkout?).",
            file=sys.stderr,
        )
        return 0
    growth, checked = result.growth, result.checked
    if not growth:
        print(f"env_access_ratchet: {checked} changed file(s) checked, no growth.")
        return 0
    print("env_access_ratchet: FAIL (ENV-002, forge-ci/ci.yml#647)", file=sys.stderr)
    for item in growth:
        print(f"  - {item.describe()}", file=sys.stderr)
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
