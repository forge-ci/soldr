"""No test file may read the clock while it is being imported.

A value taken at import is as old as the run so far. The merge queue ejected
PR #6014 because replies stamped at import were used 60 seconds later, on a
runner slower than the machine that had attested the same tests.

Checked: everything that runs at import (module and class bodies, decorators,
default arguments), and the functions of the same file that it calls. Not
followed: methods, and helpers imported from another file.
"""

from __future__ import annotations

import ast
from collections.abc import Iterator
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parents[1]
CLOCKS = frozenset(
    {
        "time.time",
        "time.time_ns",
        "time.monotonic",
        "time.monotonic_ns",
        "time.perf_counter",
        "time.perf_counter_ns",
        "datetime.datetime.now",
        "datetime.datetime.utcnow",
        "datetime.datetime.today",
        "datetime.date.today",
    }
)
# These read the clock only when they are not given a time.
CLOCKS_WITHOUT_A_TIME = frozenset({"email.utils.formatdate", "email.utils.localtime"})
FUNCTIONS = (ast.FunctionDef, ast.AsyncFunctionDef, ast.Lambda)


class ImportedNames(dict[str, str]):
    """What each imported name stands for."""


def _names(tree: ast.Module) -> ImportedNames:
    names = ImportedNames()
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            for alias in node.names:
                root = alias.name.split(".")[0]
                names[alias.asname or root] = alias.name if alias.asname else root
        elif isinstance(node, ast.ImportFrom) and not node.level:
            for alias in node.names:
                names[alias.asname or alias.name] = f"{node.module}.{alias.name}"
    return names


def _dotted(node: ast.expr, names: ImportedNames) -> str:
    if isinstance(node, ast.Name):
        return names.get(node.id, "")
    if isinstance(node, ast.Attribute):
        owner = _dotted(node.value, names)
        return f"{owner}.{node.attr}" if owner else ""
    return ""


def _is_main_guard(node: ast.AST) -> bool:
    return isinstance(node, ast.If) and "__main__" in ast.unparse(node.test)


def _calls(roots: list[ast.AST]) -> Iterator[ast.Call]:
    """Calls made when `roots` run, without the bodies of functions they define."""
    pending = list(roots)
    while pending:
        node = pending.pop()
        if _is_main_guard(node):
            continue
        if isinstance(node, ast.Call):
            yield node
        if isinstance(node, FUNCTIONS):
            pending += [d for d in node.args.defaults + node.args.kw_defaults if d]
            if not isinstance(node, ast.Lambda):
                pending += node.decorator_list
        else:
            pending += ast.iter_child_nodes(node)


def clock_reads_at_import(source: str) -> list[int]:
    """Lines that read the clock while the module is being imported."""
    tree = ast.parse(source)
    names = _names(tree)
    functions = {n.name: n for n in tree.body if isinstance(n, FUNCTIONS[:2])}
    lines: set[int] = set()
    entered: set[str] = set()
    pending: list[ast.AST] = list(tree.body)
    while pending:
        calls = list(_calls(pending))
        pending = []
        for call in calls:
            dotted = _dotted(call.func, names)
            has_time = bool(call.args) or any(
                k.arg in ("timeval", "dt") for k in call.keywords
            )
            if dotted in CLOCKS or (dotted in CLOCKS_WITHOUT_A_TIME and not has_time):
                lines.add(call.lineno)
            name = call.func.id if isinstance(call.func, ast.Name) else ""
            if name in functions and name not in entered:
                entered.add(name)
                pending += functions[name].body
    return sorted(lines)


def _test_files() -> list[Path]:
    return sorted(
        [
            *(REPO_ROOT / "tests").rglob("*.py"),
            *(REPO_ROOT / ".github" / "scripts").glob("test_*.py"),
        ]
    )


def test_no_test_file_reads_the_clock_at_import() -> None:
    files = _test_files()
    assert len(files) > 100, "the scan no longer finds the test files"
    found = [
        f"{path.relative_to(REPO_ROOT)}:{line}: reads the clock at import. "
        "Fix: read it inside the test or fixture that uses it."
        for path in files
        for line in clock_reads_at_import(path.read_text(encoding="utf-8"))
    ]
    assert not found, "\n".join(found)


@pytest.mark.parametrize(
    "source",
    [
        "import time\nNOW = time.time()",
        "from time import time as now\nNOW = now()",
        "from datetime import datetime\nclass T:\n    at = datetime.now()",
        "import datetime as d\ndef test(at=d.datetime.now()): pass",
        "from email.utils import formatdate\nSTAMP = formatdate(usegmt=True)",
        # The shape that broke PR #6014: the helper hides the read.
        "import time\ndef reply():\n    return time.time()\nGRANTED = reply()",
        "import time\ndef a():\n    return time.time()\ndef b():\n    return a()\nX = [b()]",
    ],
)
def test_a_clock_read_at_import_is_found(source: str) -> None:
    assert clock_reads_at_import(source)


@pytest.mark.parametrize(
    "source",
    [
        "import time\ndef test():\n    assert time.time()",
        "import time\nclock = lambda: time.time()",
        "import time\nCLOCK = time.time",
        "from email.utils import formatdate\nSTAMP = formatdate(0)",
        "import time\nif __name__ == '__main__':\n    print(time.time())",
    ],
)
def test_a_clock_read_later_is_allowed(source: str) -> None:
    assert clock_reads_at_import(source) == []
