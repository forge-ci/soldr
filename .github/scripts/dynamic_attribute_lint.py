#!/usr/bin/env python3
"""Reject attribute access through a string in Python (ATTR-001, soldr#6018).

`getattr(obj, "name", default)` and `setattr(obj, "name", value)` hide a field
from the type checker. A renamed field or a typo still runs, and a default turns
the mistake into a quiet fallback. Patching in tests is the same hazard.

Naming a function in `Access` counts, called or not, so an alias hides nothing.

Scope: every tracked `*.py` file and every extensionless Python script, tests
included, except `_vender/`.

Existing uses are frozen per file in `baselines/dynamic_attribute_baseline.json`.
A count must match exactly, so a removed use must lower it. `--shrink` lowers
counts and never raises one. `--base-ref` also rejects a baseline that allows a
file more than the merge base did, so raising a count by hand does not help, and
neither does moving one to another file. Only a file that Git reports as renamed
takes its counts along. A file split in two does not: replace the uses that move.
Once the file is deleted, nothing is allowed. Samples of good and bad code are in
`tests/fixtures/dynamic_attribute_samples.json`, for other tools too.

Known gaps: `vars(obj)`, `obj.__dict__`, a class's own `super().__setattr__`,
`patch` re-exported by another module, and code inside strings.

Usage:
    dynamic_attribute_lint.py [--shrink | --base-ref REF | PATH ...]
"""

# pyright: strict

from __future__ import annotations

import argparse
import ast
import asyncio
import gc
import json
import re
import sys
from collections import Counter
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path, PurePosixPath
from typing import cast

_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (_REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncGitClient,
    AsyncGitError,
    DiffStatusKind,
    DiffWorktree,
    LsFilesScope,
    RepoRelPath,
    Revision,
)

LINT = ".github/scripts/dynamic_attribute_lint.py"
BASELINE = ".github/scripts/baselines/dynamic_attribute_baseline.json"


class Access(Enum):
    GETATTR = "getattr"
    SETATTR = "setattr"
    DELATTR = "delattr"
    HASATTR = "hasattr"
    ATTRGETTER = "operator.attrgetter"
    OBJECT_SETATTR = "object.__setattr__"
    OBJECT_DELATTR = "object.__delattr__"
    OBJECT_GETATTRIBUTE = "object.__getattribute__"
    PATCH_SETATTR = "monkeypatch.setattr"
    PATCH_DELATTR = "monkeypatch.delattr"
    MOCK_PATCH = "mock.patch"


_READ_FIX = (
    "read a declared field (`obj.name`), or declare a `Protocol` for an object "
    "loaded at run time; choose by name with an enum and `match`"
)
_WRITE_FIX = "assign a declared field, or build a new value with `dataclasses.replace`"
_TEST_FIX = (
    "give the production code a typed parameter with the real dependency as its "
    "default, and pass a typed fake"
)
_FIXES: Mapping[Access, str] = {
    Access.GETATTR: _READ_FIX,
    Access.HASATTR: _READ_FIX,
    Access.ATTRGETTER: _READ_FIX,
    Access.OBJECT_GETATTRIBUTE: _READ_FIX,
    Access.SETATTR: _WRITE_FIX,
    Access.DELATTR: _WRITE_FIX,
    Access.OBJECT_SETATTR: _WRITE_FIX,
    Access.OBJECT_DELATTR: _WRITE_FIX,
    Access.PATCH_SETATTR: _TEST_FIX,
    Access.PATCH_DELATTR: _TEST_FIX,
    Access.MOCK_PATCH: _TEST_FIX,
}
_MOCK_PATCHES = frozenset(
    f"{owner}.patch{form}"
    for owner in ("unittest.mock", "mock", "mocker")
    for form in ("", ".object", ".multiple")
)
# These replace entries of a dict, not attributes (soldr#6017, Decisions).
_MOCK_DICTS = frozenset(f"{o}.patch.dict" for o in ("unittest.mock", "mock", "mocker"))


@dataclass(frozen=True)
class Site:
    line: int
    access: Access


@dataclass(frozen=True)
class Entry:
    """A frozen count: this file names this function `count` times."""

    path: str
    access: Access
    count: int


# --- Finding uses in one file -----------------------------------------------


class Meanings(dict[str, str]):
    """The dotted name each imported name stands for (PY-002)."""


# stringly: edge
def _meanings(nodes: Sequence[ast.AST]) -> Meanings:
    meanings = Meanings()
    for node in nodes:
        if isinstance(node, ast.ImportFrom):
            for alias in node.names:
                meanings[alias.asname or alias.name] = f"{node.module}.{alias.name}"
        elif isinstance(node, ast.Import):
            for alias in node.names:
                root = alias.name.split(".")[0]
                meanings[alias.asname or root] = alias.name if alias.asname else root
    return meanings


def _dotted(node: ast.AST, meanings: Meanings) -> str:
    if isinstance(node, ast.Name):
        return meanings.get(node.id, node.id)
    if isinstance(node, ast.Attribute):
        owner = _dotted(node.value, meanings)
        return f"{owner}.{node.attr}" if owner else ""
    return ""


class FormByName(dict[str, Access]):
    """Each dotted name that is a banned function (PY-002)."""


# stringly: edge
def _names_of_forms() -> FormByName:
    return FormByName(
        {
            **{access.value: access for access in Access},
            **{f"builtins.{access.value}": access for access in Access},
            **dict.fromkeys(_MOCK_PATCHES, Access.MOCK_PATCH),
        }
    )


_BY_NAME = _names_of_forms()
# Any receiver: a `MonkeyPatch` may have any name or come from a call.
_BY_METHOD: Mapping[str, Access] = {
    "setattr": Access.PATCH_SETATTR,
    "delattr": Access.PATCH_DELATTR,
}
# An attribute with another last part names nothing in `_BY_NAME` or `_MOCK_DICTS`.
_LAST_PARTS = frozenset(name.rpartition(".")[2] for name in (*_BY_NAME, *_MOCK_DICTS))
# A file without these words has no use. Parsing is the slow part of this lint.
_WORD = re.compile(
    r"\b(?:getattr|setattr|delattr|hasattr|attrgetter"
    r"|__setattr__|__delattr__|__getattribute__)\b"
)
_PATCH_WORD = re.compile(r"\bpatch\b")


# stringly: edge
def may_have_sites(source: str) -> bool:
    # Every owner in `_MOCK_PATCHES` contains "mock".
    return bool(
        _WORD.search(source) or ("mock" in source and _PATCH_WORD.search(source))
    )


# stringly: edge
def find_sites(source: str, path: str = "<source>") -> list[Site]:
    """Every place in `source` that names a function in `Access`."""
    if not may_have_sites(source):
        return []
    nodes = list(ast.walk(ast.parse(source, filename=path)))
    meanings = _meanings(nodes)
    sites: list[Site] = []
    # `patch.object` is one use and `patch.dict` is none, so the `patch` inside
    # them is not looked at. `ast.walk` yields a parent before its children.
    inner: set[ast.AST] = set()
    for node in nodes:
        if isinstance(node, ast.Name):
            access = _BY_NAME.get(meanings.get(node.id, node.id))
        elif isinstance(node, ast.Attribute) and node.attr in _LAST_PARTS:
            dotted = _dotted(node, meanings)
            access = _BY_NAME.get(dotted) or _BY_METHOD.get(node.attr)
            if access is Access.MOCK_PATCH or dotted in _MOCK_DICTS:
                inner.add(node.value)
        else:
            continue
        if access and node not in inner:
            sites.append(Site(node.end_lineno or node.lineno, access))
    return sorted(sites, key=lambda site: (site.line, site.access.name))


# --- The frozen counts ------------------------------------------------------


class CountByForm(dict[str, int]):
    """The frozen count of each form in one file, by the form's name (PY-002)."""


class CountsByPath(dict[str, CountByForm]):
    """The baseline file (PY-002)."""


# stringly: edge
def parse_baseline(text: str) -> tuple[Entry, ...]:
    """Reads the frozen counts: `{path: {form: count}}`."""
    files = cast("CountsByPath", json.loads(text))
    return tuple(
        Entry(path, Access(name), count)
        for path, counts in files.items()
        for name, count in counts.items()
    )


# stringly: edge
def render_baseline(entries: Sequence[Entry]) -> str:
    files = CountsByPath()
    for entry in sorted(entries, key=lambda e: (e.path, e.access.value)):
        counts = files.setdefault(entry.path, CountByForm())
        counts[entry.access.value] = entry.count
    return json.dumps(files, indent=2) + "\n"


def count(sites: Mapping[str, Sequence[Site]]) -> tuple[Entry, ...]:
    return tuple(
        Entry(path, access, total)
        for path, found in sites.items()
        for access, total in Counter(site.access for site in found).items()
    )


def _limit(entries: Sequence[Entry], path: str, access: Access) -> int:
    return sum(e.count for e in entries if e.path == path and e.access is access)


def shrink(frozen: Sequence[Entry], found: Sequence[Entry]) -> tuple[Entry, ...]:
    """`frozen` with every count lowered to what is left, and never raised."""
    lowered = (
        Entry(e.path, e.access, min(e.count, _limit(found, e.path, e.access)))
        for e in frozen
    )
    return tuple(entry for entry in lowered if entry.count)


# stringly: edge
def growth(
    old: Sequence[Entry], new: Sequence[Entry], renamed_from: Mapping[str, str]
) -> list[str]:
    """Files that `new` allows more uses than `old` did.

    `renamed_from` gives the old path of each file that Git reports as renamed.
    Such a file may keep its counts.
    """
    problems: list[str] = []
    for entry in new:
        before = _limit(old, renamed_from.get(entry.path, entry.path), entry.access)
        if entry.count > before:
            problems.append(
                f"{BASELINE}: ATTR-001 allows {entry.count} `{entry.access.value}` "
                f"in {entry.path}, the base allows {before}. Only a file that Git "
                f"reports as renamed may take counts along. "
                f"Fix: remove the new use; {_FIXES[entry.access]}."
            )
    return problems


# --- Checking the tree ------------------------------------------------------


# stringly: edge
def _stale(entry: Entry, left: int) -> str:
    return (
        f"{entry.path}: ATTR-001 froze {entry.count} `{entry.access.value}`, "
        f"{left} left. Fix: run dynamic_attribute_lint.py --shrink."
    )


# stringly: edge
def _problem(path: str, site: Site, frozen: int) -> str:
    note = f" ({frozen} frozen in this file)" if frozen else ""
    return (
        f"{path}:{site.line}: ATTR-001 `{site.access.value}` is illegal{note}. "
        f"Fix: {_FIXES[site.access]}."
    )


def check(sites: Mapping[str, Sequence[Site]], frozen: Sequence[Entry]) -> list[str]:
    problems: list[str] = []
    for entry in count(sites):
        limit = _limit(frozen, entry.path, entry.access)
        if entry.count > limit:
            problems += [
                _problem(entry.path, site, limit)
                for site in sites[entry.path]
                if site.access is entry.access
            ]
    for entry in frozen:
        left = sum(s.access is entry.access for s in sites.get(entry.path, ()))
        if left < entry.count:
            problems.append(_stale(entry, left))
    return problems


# stringly: edge
def is_scanned(path: str) -> bool:
    posix = PurePosixPath(path)
    return posix.parts[0] != "_vender" and posix.suffix in (".py", "")


# stringly: edge
def _is_python(path: str, source: str) -> bool:
    first_line = source.split("\n", 1)[0]
    return path.endswith(".py") or (
        first_line.startswith("#!") and "python" in first_line
    )


class SitesByPath(dict[str, list[Site]]):
    """Each scanned path and the uses found in it (PY-002)."""


def read_sites(root: Path, paths: Sequence[str]) -> SitesByPath:
    found = SitesByPath()
    for path in paths:
        file = root / path
        # Git also lists submodules and files deleted in the working tree.
        if not is_scanned(path) or not file.is_file():
            continue
        source = file.read_bytes().decode("utf-8", errors="replace")
        if _is_python(path, source):
            found[path] = find_sites(source, path)
    return found


@dataclass(frozen=True)
class Report:
    sites: SitesByPath
    problems: tuple[str, ...]


@dataclass(frozen=True)
class Options:
    shrink: bool
    base_ref: str
    paths: tuple[str, ...]


def parse_options(argv: Sequence[str]) -> Options:
    parser = argparse.ArgumentParser(description="ATTR-001")
    parser.add_argument("--shrink", action="store_true")
    parser.add_argument("--base-ref", default="")
    parser.add_argument("paths", nargs="*")
    args = parser.parse_args(argv)
    return Options(
        cast("bool", args.shrink),
        cast("str", args.base_ref),
        tuple(cast("list[str]", args.paths)),
    )


class BaseRefError(Exception):
    """The base to compare with cannot be read, so nothing can be proven."""


async def _branch_point(git: AsyncGitClient, ref: str) -> Revision:
    """The commit where this branch left `ref`."""
    try:
        tip = await git.resolve_commit(Revision(ref))
    except (AsyncGitError, ValueError) as error:
        raise BaseRefError(f"cannot read the base {ref!r}: {error}") from error
    try:
        return Revision((await git.merge_base(tip)).value)
    except AsyncGitError:
        # A shallow checkout has no merge base. The tip allows no more than it did.
        return Revision(tip.value)


async def _base_baseline(
    git: AsyncGitClient, base: Revision
) -> tuple[Entry, ...] | None:
    """The counts frozen at `base`, or None if it does not have this lint yet."""
    old = await git.show_bytes(base, RepoRelPath(BASELINE))
    if old is not None:
        return parse_baseline(old.decode("utf-8"))
    lint = await git.show_bytes(base, RepoRelPath(LINT))
    return None if lint is None else ()


class OldPaths(dict[str, str]):
    """The path that each renamed file had before (PY-002)."""


async def _renames_since(git: AsyncGitClient, base: Revision) -> OldPaths:
    changes = await git.diff_name_status(base, DiffWorktree())
    return OldPaths(
        {
            change.path: change.baseline_path
            for change in changes
            if change.status is DiffStatusKind.RENAMED and change.baseline_path
        }
    )


def _read_baseline(file: Path) -> tuple[Entry, ...]:
    return parse_baseline(file.read_text("utf-8")) if file.is_file() else ()


async def check_tree(root: Path, options: Options) -> Report:
    git = AsyncGitClient(root)
    tracked = await git.ls_files(LsFilesScope.TRACKED, nul_terminated=True)
    sites = read_sites(root, tracked)
    file = root / BASELINE
    frozen = _read_baseline(file)
    if options.shrink:
        frozen = shrink(frozen, count(sites))
        file.write_text(render_baseline(frozen), encoding="utf-8", newline="\n")
    problems = check(sites, frozen)
    if options.base_ref:
        base = await _branch_point(git, options.base_ref)
        old = await _base_baseline(git, base)
        if old is not None:
            problems += growth(old, frozen, await _renames_since(git, base))
    return Report(sites, tuple(problems))


async def _main_async(options: Options) -> int:
    if options.paths:
        # Named files are checked as new code: no frozen count applies to them.
        sites = read_sites(Path.cwd(), options.paths)
        report = Report(sites, tuple(check(sites, ())))
    else:
        try:
            report = await check_tree(_REPO_ROOT, options)
        except BaseRefError as error:
            print(f"dynamic_attribute_lint: FAIL, {error}", file=sys.stderr)
            return 1
    problems = report.problems
    for problem in problems:
        print(problem, file=sys.stderr)
    verdict = f"FAIL, {len(problems)} problem(s)" if problems else "ok"
    total = sum(len(found) for found in report.sites.values())
    print(
        f"dynamic_attribute_lint: {len(report.sites)} files, {total} uses left, {verdict}"
    )
    return 1 if problems else 0


def main(argv: Sequence[str] | None = None) -> int:
    return asyncio.run(
        _main_async(parse_options(sys.argv[1:] if argv is None else argv))
    )


if __name__ == "__main__":
    # Syntax trees hold no cycles, and collecting costs a third of the parse time.
    gc.disable()
    sys.exit(main())
