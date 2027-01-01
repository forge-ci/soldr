#!/usr/bin/env python3
"""Reject raw network calls in Python outside the shared client (NET-001, soldr#6007).

One dropped connection failed a release because a script called `urlopen`
directly, once, with no record of what failed. `network_client.HttpClient`
retries what is safe to retry, names the failure and logs every attempt.

Each place that names a function in `RawCall` counts: a call, a variable bound
to it, and a `from` import of it. So neither an alias nor a re-export hides a
call. Type annotations do not count. Importing `requests` or `httpx` counts.

Scope: every tracked `*.py` file and every extensionless Python script, except
`_vender/`, any `tests/` directory, `test_*.py` and `conftest.py`.

Exceptions name a file, a function, an exact count and a reason. One call more
or less than the count fails, so a listed file cannot gain a call unseen.

Known gaps: `socket.socket`, `asyncio.open_connection`, other HTTP libraries,
`getattr` or `importlib` lookups, `urllib.request.OpenerDirector` built by
hand, and `curl` or `wget` in a subprocess.

Usage:
    network_access_lint.py [PATH ...]    # no PATH: the whole tree
"""

# pyright: strict

from __future__ import annotations

import ast
import asyncio
import sys
from collections.abc import Iterator, Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path, PurePosixPath

_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (_REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncGitClient,
    LsFilesScope,
)


class RawCall(Enum):
    URLOPEN = "urllib.request.urlopen"
    URLRETRIEVE = "urllib.request.urlretrieve"
    BUILD_OPENER = "urllib.request.build_opener"
    HTTP_CONNECTION = "http.client.HTTPConnection"
    HTTPS_CONNECTION = "http.client.HTTPSConnection"
    CREATE_CONNECTION = "socket.create_connection"
    REQUESTS = "requests"
    HTTPX = "httpx"
    OPEN_URL = "network_client.open_url"
    OPEN_LAN_URL = "network_client.open_lan_url"
    SAFE_URL_OPENER = "network_client.SAFE_URL_OPENER"


_LIBRARIES = frozenset({RawCall.REQUESTS, RawCall.HTTPX})
# The client's raw transports. They count from whichever module they are
# imported: the call that failed the release came through `catalogue_http`.
_TRANSPORTS = frozenset(
    {RawCall.OPEN_URL, RawCall.OPEN_LAN_URL, RawCall.SAFE_URL_OPENER}
)


@dataclass(frozen=True)
class Allowed:
    """A reviewed exception: this file may name this function `count` times."""

    path: str
    call: RawCall
    count: int
    why: str


_CLIENT = ".github/scripts/network_client.py"
_TRANSFER = ".github/scripts/forge_artifact_transfer.py"
_TRANSFER_REASON = (
    "streams bulk artifacts and speaks the LAN daemon's own protocol, with its "
    "own resume and retry; it logs kinds through classify_failure"
)
_ACTION = ".github/actions/setup-soldr"
_ACTION_REASON = "the public action does not ship .github/scripts"

ALLOWED: tuple[Allowed, ...] = (
    Allowed(_CLIENT, RawCall.BUILD_OPENER, 1, "the client's own HTTPS transport"),
    Allowed(_CLIENT, RawCall.URLOPEN, 1, "the client's own plain-HTTP LAN transport"),
    Allowed(
        ".github/scripts/verify_owner_attestation.py",
        RawCall.URLOPEN,
        1,
        "runs under `python -I` from a staged copy without the client, so it has "
        "its own small retry",
    ),
    Allowed(_TRANSFER, RawCall.URLOPEN, 3, _TRANSFER_REASON),
    Allowed(_TRANSFER, RawCall.BUILD_OPENER, 1, _TRANSFER_REASON),
    Allowed(_TRANSFER, RawCall.HTTP_CONNECTION, 1, _TRANSFER_REASON),
    Allowed(_TRANSFER, RawCall.HTTPS_CONNECTION, 1, _TRANSFER_REASON),
    Allowed(
        f"{_ACTION}/_network.py",
        RawCall.URLOPEN,
        2,
        f"{_ACTION_REASON}; this is its retrying helper",
    ),
    Allowed(
        f"{_ACTION}/s3_cache.py",
        RawCall.URLOPEN,
        1,
        f"{_ACTION_REASON}; reads go through _network.read and writes are sent once",
    ),
)


# --- Finding raw calls in one file ------------------------------------------


@dataclass(frozen=True)
class Site:
    line: int
    call: RawCall


@dataclass(frozen=True)
class Binding:
    target: ast.expr
    value: ast.expr


class Meanings(dict[str, set[str]]):
    """The dotted names each local name may stand for, anywhere in the file."""

    def add(self, name: str, dotted: str) -> None:
        self.setdefault(name, set()).add(dotted)


# stringly: edge
def _raw_call(dotted: str) -> RawCall | None:
    module, _, name = dotted.rpartition(".")
    if module:
        for call in _TRANSPORTS:
            if call.value.endswith(f".{name}"):
                return call
    return next((call for call in RawCall if call.value == dotted), None)


def _library(module: str) -> RawCall | None:
    call = _raw_call(module.split(".")[0])
    return call if call in _LIBRARIES else None


def _dotted(node: ast.AST, meanings: Meanings) -> set[str]:
    if isinstance(node, ast.Name):
        return meanings.get(node.id, set())
    if isinstance(node, ast.Attribute):
        return {f"{base}.{node.attr}" for base in _dotted(node.value, meanings)}
    return set()


# stringly: edge
def _add_star_import(module: str, meanings: Meanings) -> None:
    for call in RawCall:
        owner, _, name = call.value.rpartition(".")
        if owner and owner == module:
            meanings.add(name, call.value)


# stringly: edge
def _add_import(node: ast.Import | ast.ImportFrom, meanings: Meanings) -> None:
    if isinstance(node, ast.ImportFrom):
        module = node.module or ""
        for alias in node.names:
            if alias.name == "*":
                _add_star_import(module, meanings)
            else:
                meanings.add(alias.asname or alias.name, f"{module}.{alias.name}")
        return
    for alias in node.names:
        # `import a.b` binds `a`; `import a.b as c` binds the whole path.
        root = alias.name.split(".")[0]
        meanings.add(alias.asname or root, alias.name if alias.asname else root)


def _bindings(nodes: Sequence[ast.AST]) -> Iterator[Binding]:
    for node in nodes:
        if isinstance(node, ast.Assign):
            for target in node.targets:
                yield Binding(target, node.value)
        elif isinstance(node, (ast.AnnAssign, ast.NamedExpr)) and node.value:
            yield Binding(node.target, node.value)


def _meanings(nodes: Sequence[ast.AST]) -> Meanings:
    meanings = Meanings()
    for node in nodes:
        if isinstance(node, (ast.Import, ast.ImportFrom)):
            _add_import(node, meanings)
    # A name bound to a module or function stands for it: `r = urllib.request`.
    # A chain of such names needs one pass per link; real code has one or two.
    for _ in range(3):
        for binding in _bindings(nodes):
            if isinstance(binding.target, ast.Name):
                for dotted in list(_dotted(binding.value, meanings)):
                    meanings.add(binding.target.id, dotted)
    return meanings


def _annotation(node: ast.AST) -> ast.AST | None:
    if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
        return node.returns
    return node.annotation if isinstance(node, (ast.arg, ast.AnnAssign)) else None


def _without_annotations(tree: ast.AST) -> list[ast.AST]:
    """Every node, except those inside a type annotation."""
    found: list[ast.AST] = []
    pending: list[ast.AST] = [tree]
    while pending:
        node = pending.pop()
        found.append(node)
        skipped = _annotation(node)
        pending += [
            child for child in ast.iter_child_nodes(node) if child is not skipped
        ]
    return found


def _imported_sites(node: ast.Import | ast.ImportFrom) -> Iterator[Site]:
    if isinstance(node, ast.Import):
        calls = [_library(alias.name) for alias in node.names]
    else:
        module = node.module or ""
        library = None if node.level else _library(module)
        calls = (
            [library]
            if library
            else [_raw_call(f"{module}.{alias.name}") for alias in node.names]
        )
    yield from (Site(node.lineno, call) for call in calls if call)


# stringly: edge
def _bare_names() -> tuple[str, ...]:
    return tuple(call.value.rpartition(".")[2] for call in RawCall)


# A file without any of these words cannot name a raw call, so skip parsing it.
_NAMES = _bare_names()


# stringly: edge
def find_sites(source: str) -> list[Site]:
    """Every place in `source` that names a raw network function."""
    if not any(name in source for name in _NAMES):
        return []
    nodes = _without_annotations(ast.parse(source))
    meanings = _meanings(nodes)
    sites: list[Site] = []
    for node in nodes:
        if isinstance(node, (ast.Import, ast.ImportFrom)):
            sites += _imported_sites(node)
        elif isinstance(node, (ast.Name, ast.Attribute)) and isinstance(
            node.ctx, ast.Load
        ):
            calls = {_raw_call(dotted) for dotted in _dotted(node, meanings)}
            # A library counts where it is imported, not at every use.
            sites += [
                Site(node.lineno, call)
                for call in calls
                if call and call not in _LIBRARIES
            ]
    return sorted(sites, key=lambda site: (site.line, site.call.name))


# --- Checking the tree ------------------------------------------------------


# stringly: edge
def is_scanned(path: str) -> bool:
    posix = PurePosixPath(path)
    if posix.parts[0] == "_vender" or "tests" in posix.parts[:-1]:
        return False
    if posix.name.startswith("test_") or posix.name == "conftest.py":
        return False
    return posix.suffix in (".py", "")


# stringly: edge
def _is_python(path: str, source: str) -> bool:
    first_line = source.split("\n", 1)[0]
    return path.endswith(".py") or (
        first_line.startswith("#!") and "python" in first_line
    )


# stringly: edge
def _too_many(path: str, site: Site, allowance: str) -> str:
    return (
        f"{path}:{site.line}: NET-001 raw network call `{site.call.value}`{allowance}. "
        "Fix: `from network_client import HttpClient` (.github/scripts) and use "
        "`HttpClient().fetch(url)`, or `.download(url, path, policy=...)` for a file."
    )


# stringly: edge
def _too_few(entry: Allowed, found: int) -> str:
    return (
        f"{entry.path}: NET-001 exception allows {entry.count} `{entry.call.value}`, "
        f"found {found}. Fix: lower or remove the entry in "
        ".github/scripts/network_access_lint.py."
    )


def _check_call(
    path: str, call: RawCall, sites: Sequence[Site], allowed: Sequence[Allowed]
) -> list[str]:
    found = [site for site in sites if site.call is call]
    entry = next((e for e in allowed if e.path == path and e.call is call), None)
    limit = entry.count if entry else 0
    if len(found) > limit:
        note = f" ({len(found)} found, {limit} allowed)" if entry else ""
        return [_too_many(path, site, note) for site in found]
    if entry and len(found) < limit:
        return [_too_few(entry, len(found))]
    return []


def check(
    sources: Mapping[str, str], allowed: Sequence[Allowed] = ALLOWED
) -> list[str]:
    """One line for each violation in `sources`, which maps a path to its text."""
    problems = [_too_few(entry, 0) for entry in allowed if entry.path not in sources]
    if len({(entry.path, entry.call) for entry in allowed}) != len(allowed):
        problems.append("NET-001 exceptions list one file and function twice.")
    for path, source in sorted(sources.items()):
        try:
            sites = find_sites(source)
        except (SyntaxError, ValueError) as error:
            problems.append(f"{path}: NET-001 cannot parse this file: {error}")
            continue
        for call in RawCall:
            problems += _check_call(path, call, sites, allowed)
    return problems


class Sources(dict[str, str]):
    """Each scanned path and its text (PY-002)."""


def read_sources(root: Path, paths: Sequence[str]) -> Sources:
    sources = Sources()
    for path in paths:
        file = root / path
        # Git also lists submodules and files deleted in the working tree.
        if not is_scanned(path) or not file.is_file():
            continue
        source = file.read_bytes().decode("utf-8", errors="replace")
        if _is_python(path, source):
            sources[path] = source
    return sources


def main(argv: Sequence[str] | None = None) -> int:
    named = list(sys.argv[1:] if argv is None else argv)
    if named:
        # Named files are checked as new code: no exception applies to them.
        sources = Sources({path: Path(path).read_text("utf-8") for path in named})
        problems = check(sources, allowed=())
    else:
        git = AsyncGitClient(_REPO_ROOT)
        tracked = asyncio.run(git.ls_files(LsFilesScope.TRACKED, nul_terminated=True))
        sources = read_sources(_REPO_ROOT, tracked)
        problems = check(sources)
    for problem in problems:
        print(problem, file=sys.stderr)
    verdict = f"FAIL, {len(problems)} problem(s)" if problems else "ok"
    print(f"network_access_lint: {len(sources)} Python files, {verdict}")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
