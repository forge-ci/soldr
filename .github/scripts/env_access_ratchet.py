#!/usr/bin/env python3
"""Reject raw environment access (ENV-002, forge-ci/ci.yml#647, soldr#4856).

Every tracked source must be clean, even without a merge base. Only typed
adapters and the exact downstream build script fixtures are exempt.
The inventory lists pinned fixture reads separately. An explicit base ref
also checks the branch against the merge base.

## What is counted

* **Rust** (`*.rs`, after masking comments and string literals):
  `env::var(`, `env::var_os(`, `env::vars(`, `env::vars_os(`,
  `env::set_var(`, `env::remove_var(` (with or without a `std::` prefix), and
  the child-environment builders `.env(`, `.envs(`, `.env_remove(`,
  `.env_clear(`. Typed calls (`EnvKey::X.get_os()`, `cmd.env_key(..)`,
  `cmd.env_remove_key(..)`) are not counted.
* **Python** (`*.py`, AST): `os.environ`, `os.getenv`, `os.putenv`,
  `os.unsetenv`, the same names imported from `os`, and `env=` keyword
  arguments -- except an `env=` the adapter built: a direct
  `_env.child_env(...)` / `_env.snapshot()` call, or a local name every
  binding of which is such a call and which is never mutated in place
  (subscript store or delete, `.update`, `.pop`, `.setdefault`, `.clear`,
  `|=`). Those keys went through `EnvKey`, so they are typed access.

The count is lexical and overcounts (a `.env(` on a non-`Command` type
counts). That is fine for a ratchet: the number only has to be comparable
between the merge base and HEAD of the same file.

Usage:
    env_access_ratchet.py --base-ref origin/main [--base-sha SHA]
    env_access_ratchet.py --list   # per-file inventory, exit 0
"""

# pyright: strict

from __future__ import annotations

import argparse
import ast
import asyncio
import hashlib
import re
import sys
from collections.abc import Iterator
from dataclasses import dataclass
from pathlib import Path, PurePosixPath
from typing import NamedTuple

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

_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (_REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncGitClient,
    AsyncGitError,
    DiffFilter,
    DiffHead,
    DiffStatusKind,
    LsFilesScope,
    RepoRelPath,
    Revision,
)

ADAPTERS = frozenset(
    {
        "crates/soldr-core/src/core/env.rs",
        "crates/soldr-platform/src/bootstrap_env.rs",
        "crates/soldr-core/src/core/env_family.rs",
        "dylints/soldr_dylints/src/ui_harness_env.rs",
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
    if source.find("env") == -1:
        return 0
    masked = mask_comments_and_strings(source)
    return len(RUST_PROCESS_ENV_RE.findall(masked)) + len(
        RUST_CHILD_ENV_RE.findall(masked)
    )


ADAPTER_MODULE_ALIAS = "_env"
ADAPTER_BUILDERS = frozenset({"child_env", "snapshot"})
DICT_MUTATORS = frozenset({"update", "pop", "popitem", "setdefault", "clear"})
FUNCTION_NODES = (ast.FunctionDef, ast.AsyncFunctionDef, ast.Lambda)


@dataclass(frozen=True)
class ScopedKeyword:
    """An `env=` keyword and the innermost function (or module) holding it."""

    keyword: ast.keyword
    scope: ast.AST


def _is_adapter_build(node: ast.AST | None) -> bool:
    return (
        isinstance(node, ast.Call)
        and isinstance(node.func, ast.Attribute)
        and node.func.attr in ADAPTER_BUILDERS
        and isinstance(node.func.value, ast.Name)
        and node.func.value.id == ADAPTER_MODULE_ALIAS
    )


# stringly: edge
def _is_env_keyword(child: ast.AST) -> bool:
    return isinstance(child, ast.keyword) and child.arg == "env"


def _env_keywords(node: ast.AST, scope: ast.AST) -> Iterator[ScopedKeyword]:
    for child in ast.iter_child_nodes(node):
        if _is_env_keyword(child):
            assert isinstance(child, ast.keyword)
            yield ScopedKeyword(child, scope)
        inner = child if isinstance(child, FUNCTION_NODES) else scope
        yield from _env_keywords(child, inner)


def _names(target: ast.AST, name: str) -> bool:
    return any(isinstance(n, ast.Name) and n.id == name for n in ast.walk(target))


def _subscripts(target: ast.AST, name: str) -> bool:
    return any(
        isinstance(n, ast.Subscript)
        and isinstance(n.value, ast.Name)
        and n.value.id == name
        for n in ast.walk(target)
    )


def _is_parameter(name: str, scope: ast.AST) -> bool:
    if not isinstance(scope, FUNCTION_NODES):
        return False
    params = scope.args
    every = [*params.posonlyargs, *params.args, *params.kwonlyargs]
    every += [a for a in (params.vararg, params.kwarg) if a is not None]
    return any(arg.arg == name for arg in every)


def _mutates(node: ast.AST, name: str) -> bool:
    """`name` is changed in place, or rebound by a loop or `with` target."""
    if isinstance(node, ast.Delete):
        return any(_subscripts(target, name) for target in node.targets)
    if isinstance(node, ast.AugAssign):
        return _names(node.target, name)
    if isinstance(node, (ast.For, ast.AsyncFor)):
        return _names(node.target, name)
    if isinstance(node, (ast.With, ast.AsyncWith)):
        return any(
            item.optional_vars is not None and _names(item.optional_vars, name)
            for item in node.items
        )
    return (
        isinstance(node, ast.Call)
        and isinstance(node.func, ast.Attribute)
        and node.func.attr in DICT_MUTATORS
        and isinstance(node.func.value, ast.Name)
        and node.func.value.id == name
    )


@dataclass(frozen=True)
class Binding:
    """One assignment target and the value bound to it (None when bare)."""

    target: ast.AST
    value: ast.AST | None


def _bindings(node: ast.AST) -> Iterator[Binding]:
    if isinstance(node, ast.Assign):
        for target in node.targets:
            yield Binding(target, node.value)
    elif isinstance(node, ast.AnnAssign):
        yield Binding(node.target, node.value)
    elif isinstance(node, ast.NamedExpr):
        yield Binding(node.target, node.value)


def _adapter_built_name(name: str, scope: ast.AST) -> bool:
    """True when every binding of `name` in `scope` is an adapter build and
    the mapping is never mutated in place there."""
    if _is_parameter(name, scope):
        return False
    bound = False
    for node in ast.walk(scope):
        if _mutates(node, name):
            return False
        for binding in _bindings(node):
            if _subscripts(binding.target, name):
                return False
            if not _names(binding.target, name):
                continue
            if not (
                isinstance(binding.target, ast.Name)
                and _is_adapter_build(binding.value)
            ):
                return False
            bound = True
    return bound


def _typed_child_env(scoped: ScopedKeyword) -> bool:
    value = scoped.keyword.value
    if _is_adapter_build(value):
        return True
    return isinstance(value, ast.Name) and _adapter_built_name(value.id, scoped.scope)


# stringly: edge
def _is_os_module_name(name: str | None) -> bool:
    return name == "os"


def _python_os_env_count(tree: ast.AST) -> int:
    imported: set[str] = set()
    os_attr_count = 0
    load_names: list[str] = []
    for node in ast.walk(tree):
        if isinstance(node, ast.ImportFrom) and _is_os_module_name(node.module):
            for alias in node.names:
                if alias.name in PY_OS_ENV_NAMES:
                    imported.add(alias.asname or alias.name)
        elif (
            isinstance(node, ast.Attribute)
            and node.attr in PY_OS_ENV_NAMES
            and isinstance(node.value, ast.Name)
            and _is_os_module_name(node.value.id)
        ):
            os_attr_count += 1
        elif isinstance(node, ast.Name) and isinstance(node.ctx, ast.Load):
            load_names.append(node.id)
    if not imported:
        return os_attr_count
    return os_attr_count + sum(1 for name in load_names if name in imported)


def python_count(source: str) -> int:
    if source.find("env") == -1:
        return 0
    try:
        tree = ast.parse(source)
    except (SyntaxError, ValueError):
        return 0
    count = _python_os_env_count(tree)
    if source.find("env=") != -1 or source.find("env =") != -1:
        count += sum(
            1 for scoped in _env_keywords(tree, tree) if not _typed_child_env(scoped)
        )
    return count


# These build scripts reproduce downstream crates that read Cargo inputs directly.
# Pin the complete source (normalized for Git line endings). Any edit restores
# the full raw count until the fixture is reviewed again.
FIXTURE_SHA256 = {
    "ci/fixtures/cxx-stdlib-pin/build.rs": "96a37a984c55b135c446a1ac96a53f5e0ff94e19a2ea9c024e77bd023195a4d1",
    "crates/soldr-cli/tests/fixtures/windows-msvc-default/build.rs": "efe800e86f7e854063aeec137ce9d16e2f2306dfce35685b4dd31721e5fbe31f",
    # Dylint UI test fixtures for `ban_direct_rustc_wrapper_env_mutation`
    # intentionally exercise raw `.env(...)` / `.env_remove(...)` calls (soldr#5133).
    "dylints/soldr_dylints/ui/ban_direct_rustc_wrapper_env_mutation/disallowed_direct_wrapper_mutation.rs": "5cc87e8f5a81a3e8aa81cfadf94b21d69bf6e7d66b6f63b570d626751c11fa98",
    "dylints/soldr_dylints/ui/ban_direct_rustc_wrapper_env_mutation/allowed_other_env_keys.rs": "ea9064e7e22a0373e292281f1d846c939c0aa27a3ac7f82433061ba612d03d93",
    # Likewise for `ban_proc_macro_env_read`: raw reads are what it checks.
    "dylints/soldr_dylints/ui/ban_proc_macro_env_read/allowed_approved_names.rs": "4976e2be03abf2a8644ad3e5c0b57e3c68ecd95f8bd9c6ca731305c497ccd616",
    "dylints/soldr_dylints/ui/ban_proc_macro_env_read/allowed_normal_library.rs": "560b9c96d9639d008e9597ea201b4940ec3422118c056aeb4f17a03202f018ae",
    "dylints/soldr_dylints/ui/ban_proc_macro_env_read/allowed_own_test_build.rs": "a01a8ad67e45931440e476deb04e855eb1bffc2fc792072a9cd4761e7c8484e9",
    "dylints/soldr_dylints/ui/ban_proc_macro_env_read/auxiliary/env_macros.rs": "8519089ca4b17b47ab21b07e3993e58de80d65292a7fc39405a0ad20c22c3171",
    "dylints/soldr_dylints/ui/ban_proc_macro_env_read/crates/zccache-macros/disallowed_vendored_path.rs": "f279c4a47ce60f8863ab804f1d82f82a20568790b56de15193a1fc20c06dfe4d",
    "dylints/soldr_dylints/ui/ban_proc_macro_env_read/disallowed_manifest_dir.rs": "ad6d9aeba4d6f487ff154233fe40b0bd8f1ec6a81869f5b2adc83eb77f0ffa2c",
    "dylints/soldr_dylints/ui/ban_proc_macro_env_read/disallowed_non_literal_name.rs": "cdb7ebbffcfe7373aa027e82a383e99fe98630260f6e773e03ce44296cb34027",
    "dylints/soldr_dylints/ui/ban_proc_macro_env_read/disallowed_unlisted_name.rs": "0737422cc20ffeb2819409602986c2ff78cd69dfb01d9019311b1c64ec2301b8",
    "dylints/soldr_dylints/ui/ban_proc_macro_env_read/disallowed_whole_environment.rs": "e0048e3fb0c7e986cd2e34fd07a14699942a76699cbfbb57eb1368dca10b6447",
}


def pinned_fixture(path: str, source: str) -> bool:
    expected = FIXTURE_SHA256.get(path)
    return (
        expected is not None
        and hashlib.sha256(source.replace("\r\n", "\n").encode()).hexdigest()
        == expected
    )


def count(path: str, source: str | None) -> int:
    if source is None or path in ADAPTERS:
        return 0
    suffix = PurePosixPath(path).suffix
    if suffix == ".rs":
        return 0 if pinned_fixture(path, source) else rust_count(source)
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


def _git() -> AsyncGitClient:
    return AsyncGitClient(Path.cwd())


async def changed_files(base: str) -> list[ChangedFile]:
    """Every added/modified/renamed file, with its base path when it has one."""
    entries = await _git().diff_name_status(
        Revision(base),
        DiffHead(),
        detect_renames=True,
        diff_filter=DiffFilter.ADDED_MODIFIED_RENAMED,
    )
    pairs: list[ChangedFile] = []
    for entry in entries:
        if entry.status is DiffStatusKind.RENAMED and entry.baseline_path is not None:
            pairs.append(ChangedFile(entry.path, entry.baseline_path))
        elif entry.status is DiffStatusKind.ADDED:
            pairs.append(ChangedFile(entry.path, None))
        elif entry.status is DiffStatusKind.MODIFIED:
            pairs.append(ChangedFile(entry.path, entry.path))
    return sorted(
        (pair for pair in pairs if is_scanned(pair.path)),
        key=lambda pair: (pair.path, pair.base_path or ""),
    )


def read_worktree(path: str) -> str | None:
    try:
        return Path(path).read_bytes().decode("utf-8", errors="replace")
    except OSError:
        return None


async def read_at_ref(ref: str, path: str) -> str | None:
    try:
        blob = await _git().show_bytes(Revision(ref), RepoRelPath(path))
    except (AsyncGitError, ValueError):
        return None
    if blob is None:
        return None
    return blob.decode("utf-8", errors="replace")


async def evaluate(base_ref: str, base_sha: str | None = None) -> Evaluation:
    base = await resolve_base(base_ref, base_sha)
    growth: list[Growth] = []
    files = await changed_files(base)
    for changed in files:
        path, base_path = changed.path, changed.base_path
        after = count(path, read_worktree(path))
        before = (
            0
            if base_path is None
            else count(base_path, await read_at_ref(base, base_path))
        )
        if after > before:
            growth.append(Growth(path, base_path, before, after))
    return Evaluation(growth, len(files))


async def inventory() -> list[InventoryRow]:
    tracked = await _git().ls_files(LsFilesScope.TRACKED, nul_terminated=True)
    rows: list[InventoryRow] = []
    for path in tracked:
        if not is_scanned(path):
            continue
        found = count(path, read_worktree(path))
        if found:
            rows.append(InventoryRow(path, found))
    rows.sort(key=lambda row: (-row.count, row.path))
    return rows


class _CliArgs(NamedTuple):
    base_ref: str | None
    base_sha: str | None
    list_all: bool


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _CliArgs:
    raw = parser.parse_args(argv)
    if (
        not isinstance(raw.base_ref, str | None)
        or not isinstance(raw.base_sha, str | None)
        or not isinstance(raw.list_all, bool)
    ):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(base_ref=raw.base_ref, base_sha=raw.base_sha, list_all=raw.list_all)


async def _main_async(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--base-ref")
    parser.add_argument("--base-sha", default=None)
    parser.add_argument("--list", dest="list_all", action="store_true")
    args = _parse_cli_args(parser, argv)

    rows = await inventory()
    if args.list_all or rows or not (args.base_ref or args.base_sha):
        for path in FIXTURE_SHA256:
            source = read_worktree(path)
            if source and pinned_fixture(path, source):
                print(f"  {rust_count(source):5d} pinned fixture reads in {path}")
        print(
            f"env_access_ratchet: {sum(row.count for row in rows)} raw sites in {len(rows)} files"
        )
        for row in rows:
            print(f"  {row.count:5d} {row.path}")
        if rows and not args.list_all:
            print("env_access_ratchet: FAIL (ENV-002)", file=sys.stderr)
            return 1
        return 0

    try:
        result = await evaluate(args.base_ref or "origin/main", args.base_sha)
    except NoMergeBase:
        print(
            f"env_access_ratchet: zero raw sites, no merge base with {args.base_ref} "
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


def main(argv: list[str] | None = None) -> int:
    return asyncio.run(_main_async(argv))


if __name__ == "__main__":
    raise SystemExit(main())
