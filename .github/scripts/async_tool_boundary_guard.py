#!/usr/bin/env python3
"""Fast PR AST guard enforcing the Python async typed-command & raw git/gh boundary
(soldr#5548, soldr#5659).

Enforces two invariants:

1. **Migrated Python async tool families** (`ci/_tools/async_*.py`,
   `ci/_tools/_async_*.py`, `src/soldr/_async_process.py` — including
   `async_git*.py`, `async_github*.py`, `async_cargo*.py`):
   - Every public method on `Async*Client` classes (outside `__init__`,
     `@classmethod` factories, `@property` accessors, `@staticmethod` helpers,
     and dunder methods) MUST be `async def`.
   - Zero synchronous subprocess launches (`subprocess.*`, `run_captured`,
     `checked_output`, `os.system`) or blocking `time.sleep`.
   - Raw `asyncio.create_subprocess_exec` / `asyncio.create_subprocess_shell`
     is confined strictly to `src/soldr/_async_process.py`.
   - Pure manifests (`ci/_tools/async_*_manifest.py`) perform zero blocking
     `.resolve()` calls and zero subprocess calls.
   - Every migrated async module carries `# pyright: strict`.

2. **Bidirectional zero-slack raw `git` / `gh` AST ban (pinned 0/0, soldr#5659):**
   - Zero raw `git` or `gh` subprocess invocations anywhere in production Python
     (`src/`, `ci/`, `.github/scripts/`, `tools/`, `.claude/hooks/`) outside
     `ci/_tools/*_manifest.py` — covering direct literals, single-hop local
     argv bindings, `args=` keyword calls, and `create_subprocess_exec("git", ...)`.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import ast
import sys
from collections import Counter
from dataclasses import dataclass
from enum import Enum
from pathlib import Path, PurePosixPath

ROOT = Path(__file__).resolve().parents[2]
ASYNC_TRANSPORT_OWNER = "src/soldr/_async_process.py"
RAW_TOOL_SCAN_DIRS: tuple[str, ...] = (
    "src",
    "ci",
    ".github/scripts",
    ".github/actions/setup-soldr",
    "tools",
    ".claude/hooks",
)

# Sealed standalone runtime surfaces where raw `subprocess.*` / `run_captured`
# launches are unconditionally forbidden (0/0, soldr#5725).
SEALED_RAW_SUBPROCESS_FILES: tuple[str, ...] = (
    "src/soldr/__init__.py",
    "src/soldr/_bundle_bins.py",
)
SEALED_RAW_SUBPROCESS_DIRS: tuple[str, ...] = (".github/actions/setup-soldr",)

_SEALED_FORBIDDEN_CALLS: frozenset[str] = frozenset(
    {
        "subprocess.run",
        "subprocess.Popen",
        "subprocess.check_call",
        "subprocess.check_output",
        "subprocess.call",
        "Popen",
        "run_captured",
        "checked_output",
        "os.system",
        "asyncio.create_subprocess_exec",
        "asyncio.create_subprocess_shell",
        "create_subprocess_exec",
        "create_subprocess_shell",
    }
)
_SEALED_FORBIDDEN_ATTR_TAILS: frozenset[str] = frozenset(
    {
        "run_captured",
        "checked_output",
    }
)

# Bidirectional zero-slack baselines for raw `git` and `gh` subprocess calls
# outside `ci/_tools/*_manifest.py`. Pinned at 0/0 (soldr#5659).
RAW_GIT_BASELINE: dict[str, int] = {}
RAW_GH_BASELINE: dict[str, int] = {}

_FORBIDDEN_SYNC_CALLS: frozenset[str] = frozenset(
    {
        "subprocess.run",
        "subprocess.Popen",
        "subprocess.check_call",
        "subprocess.check_output",
        "subprocess.call",
        "run_captured",
        "checked_output",
        "os.system",
        "time.sleep",
    }
)

_RAW_ASYNC_SUBPROCESS_CALLS: frozenset[str] = frozenset(
    {
        "asyncio.create_subprocess_exec",
        "asyncio.create_subprocess_shell",
        "create_subprocess_exec",
        "create_subprocess_shell",
    }
)

_BLOCKING_MANIFEST_ATTRS: frozenset[str] = frozenset({"resolve"})

_SUBPROCESS_ARGV_CALLEES: frozenset[str] = frozenset(
    {
        "subprocess.run",
        "subprocess.Popen",
        "subprocess.check_call",
        "subprocess.check_output",
        "subprocess.call",
        "Popen",
        "run",
        "run_captured",
        "checked_output",
        "execute_async",
        "AsyncCommandStream.spawn",
        "runner",
        "_run",
        "_call",
        "_checked",
        "run_cmd",
        "run_command",
    }
)

_SUBPROCESS_ARGV_ATTR_TAILS: frozenset[str] = frozenset(
    {
        "run_captured",
        "checked_output",
        "execute_async",
    }
)

_EXEC_VARARG_CALLEES: frozenset[str] = frozenset(
    {
        "asyncio.create_subprocess_exec",
        "create_subprocess_exec",
    }
)

_GIT_BINARIES: frozenset[str] = frozenset({"git", "git.exe"})
_GH_BINARIES: frozenset[str] = frozenset({"gh", "gh.exe"})
_ARGS_KW_NAMES: frozenset[str] = frozenset({"args", "argv", "cmd"})
_PYCACHE_DIRS: frozenset[str] = frozenset({"__pycache__"})


class RawToolKind(Enum):
    """Banned raw external CLI executable."""

    GIT = "git"
    GH = "gh"


@dataclass(frozen=True)
class RawToolFinding:
    """One detected raw ``git`` or ``gh`` subprocess call outside manifests."""

    path: str
    line: int
    tool: RawToolKind
    callee: str


@dataclass(frozen=True)
class RatchetReport:
    """Bidirectional zero-slack ratchet verdict."""

    exceeded: tuple[str, ...]
    stale: tuple[str, ...]


@dataclass(frozen=True)
class _LocalArgvBinding:
    name: str
    tool: RawToolKind


def _dotted_name(node: ast.expr) -> str | None:
    if isinstance(node, ast.Name):
        return node.id
    if isinstance(node, ast.Attribute):
        parent = _dotted_name(node.value)
        return f"{parent}.{node.attr}" if parent else node.attr
    return None


def _has_decorator(node: ast.FunctionDef, names: frozenset[str]) -> bool:
    for dec in node.decorator_list:
        dotted = _dotted_name(dec)
        if dotted in names:
            return True
    return False


def _basename_lower(program: str) -> str:
    return PurePosixPath(program.replace("\\", "/")).name.lower()


def _classify_program_literal(node: ast.expr) -> RawToolKind | None:
    if not (isinstance(node, ast.Constant) and isinstance(node.value, str)):
        return None
    base = _basename_lower(node.value)
    if base in _GIT_BINARIES:
        return RawToolKind.GIT
    if base in _GH_BINARIES:
        return RawToolKind.GH
    return None


def _classify_argv_expr(node: ast.expr) -> RawToolKind | None:
    if isinstance(node, (ast.List, ast.Tuple)) and node.elts:
        return _classify_program_literal(node.elts[0])
    return None


def _is_argv_exec_callee(name: str) -> bool:
    if name in _SUBPROCESS_ARGV_CALLEES:
        return True
    tail = name.rsplit(".", 1)[-1]
    return tail in _SUBPROCESS_ARGV_ATTR_TAILS


def _extract_argv_arg(call: ast.Call) -> ast.expr | None:
    if call.args:
        return call.args[0]
    for kw in call.keywords:
        if kw.arg is not None and kw.arg in _ARGS_KW_NAMES:
            return kw.value
    return None


def _scope_bindings(scope: ast.AST) -> tuple[_LocalArgvBinding, ...]:
    body: list[ast.stmt] = getattr(scope, "body", [])
    bindings: list[_LocalArgvBinding] = []
    for stmt in body:
        if (
            isinstance(stmt, ast.Assign)
            and len(stmt.targets) == 1
            and isinstance(stmt.targets[0], ast.Name)
        ):
            tool = _classify_argv_expr(stmt.value)
            if tool is not None:
                bindings.append(_LocalArgvBinding(name=stmt.targets[0].id, tool=tool))
        elif isinstance(stmt, ast.AnnAssign) and isinstance(stmt.target, ast.Name):
            if stmt.value is not None:
                tool = _classify_argv_expr(stmt.value)
                if tool is not None:
                    bindings.append(_LocalArgvBinding(name=stmt.target.id, tool=tool))
    return tuple(bindings)


def _lookup_binding(
    bindings: tuple[_LocalArgvBinding, ...], name: str
) -> RawToolKind | None:
    for item in reversed(bindings):
        if item.name == name:
            return item.tool
    return None


def is_manifest_exempt_path(rel_path: str) -> bool:
    """Return True strictly for sealed manifest renderers under ``ci/_tools/``."""
    return rel_path.startswith("ci/_tools/") and rel_path.endswith("_manifest.py")


def is_production_scan_path(rel_path: str) -> bool:
    """Return True for production Python files (keeps ``ci/workspace_test.py``)."""
    name = PurePosixPath(rel_path).name
    if name.startswith("test_"):
        return False
    return not is_manifest_exempt_path(rel_path)


# stringly: edge
def _tool_wire(tool: RawToolKind) -> str:
    return tool.value


def _scan_call_for_raw_tool(
    rel_path: str,
    node: ast.Call,
    bindings: tuple[_LocalArgvBinding, ...],
) -> RawToolFinding | None:
    callee = _dotted_name(node.func)
    if not callee:
        return None
    tool: RawToolKind | None = None
    if callee in _EXEC_VARARG_CALLEES and node.args:
        tool = _classify_program_literal(node.args[0])
    elif _is_argv_exec_callee(callee):
        arg0 = _extract_argv_arg(node)
        if arg0 is not None:
            tool = _classify_argv_expr(arg0)
            if tool is None and isinstance(arg0, ast.Name):
                tool = _lookup_binding(bindings, arg0.id)
    if tool is None:
        return None
    return RawToolFinding(path=rel_path, line=node.lineno, tool=tool, callee=callee)


def scan_raw_git_gh_source(rel_path: str, source: str) -> list[RawToolFinding]:
    """AST-scan one Python file for raw ``git`` / ``gh`` subprocess invocations."""
    if is_manifest_exempt_path(rel_path):
        return []
    try:
        tree = ast.parse(source, filename=rel_path)
    except SyntaxError:
        return []

    seen: set[RawToolFinding] = set()
    scopes: list[ast.AST] = [tree]
    for node in ast.walk(tree):
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
            scopes.append(node)

    for scope in scopes:
        bindings = _scope_bindings(scope)
        for node in ast.walk(scope):
            if isinstance(node, ast.Call):
                hit = _scan_call_for_raw_tool(rel_path, node, bindings)
                if hit is not None:
                    seen.add(hit)
    return sorted(
        seen, key=lambda item: (item.line, _tool_wire(item.tool), item.callee)
    )


def evaluate_raw_tool_ratchet(
    actual: dict[str, int],
    baseline: dict[str, int],
    label: str,
) -> RatchetReport:
    """Bidirectional zero-slack ratchet comparing actual counts against baseline."""
    exceeded: list[str] = []
    stale: list[str] = []
    for path, count in sorted(actual.items()):
        expected = baseline.get(path, 0)
        if count > expected:
            exceeded.append(
                f"{path}: found {count} raw `{label}` subprocess call(s) "
                f"(baseline: {expected}; route via `ci/_tools/` typed client, soldr#5659)"
            )
        elif count < expected:
            stale.append(
                f"{path}: found {count} raw `{label}` call(s), below baseline {expected} "
                f"— lower `{path!r}` to {count} (soldr#5659)"
            )
    for path, expected in sorted(baseline.items()):
        if expected > 0 and path not in actual:
            stale.append(
                f"{path}: baseline expects {expected} raw `{label}` call(s) but found 0 "
                "— remove stale baseline entry (soldr#5659)"
            )
    return RatchetReport(exceeded=tuple(exceeded), stale=tuple(stale))


def production_python_files(root: Path = ROOT) -> list[Path]:
    """Return all production Python files scanned for raw ``git`` / ``gh`` calls."""
    files: list[Path] = []
    for rel_dir in RAW_TOOL_SCAN_DIRS:
        base = root / rel_dir
        if not base.is_dir():
            continue
        for path in sorted(base.rglob("*.py")):
            if _PYCACHE_DIRS.intersection(path.parts):
                continue
            rel = path.relative_to(root).as_posix()
            if is_production_scan_path(rel):
                files.append(path)
    return files


def check_raw_git_gh_tree(
    root: Path = ROOT,
    *,
    git_baseline: dict[str, int] | None = None,
    gh_baseline: dict[str, int] | None = None,
) -> list[str]:
    """Enforce the bidirectional 0/0 raw ``git`` / ``gh`` AST ban across ``root``."""
    active_git_base = RAW_GIT_BASELINE if git_baseline is None else git_baseline
    active_gh_base = RAW_GH_BASELINE if gh_baseline is None else gh_baseline

    git_counts: Counter[str] = Counter()
    gh_counts: Counter[str] = Counter()
    findings: list[RawToolFinding] = []

    for path in production_python_files(root):
        rel = path.relative_to(root).as_posix()
        source = path.read_text(encoding="utf-8")
        for item in scan_raw_git_gh_source(rel, source):
            findings.append(item)
            if item.tool is RawToolKind.GIT:
                git_counts[rel] += 1
            else:
                gh_counts[rel] += 1

    violations: list[str] = []
    for label, counts, baseline in (
        ("git", dict(git_counts), active_git_base),
        ("gh", dict(gh_counts), active_gh_base),
    ):
        report = evaluate_raw_tool_ratchet(counts, baseline, label)
        violations.extend(report.exceeded)
        violations.extend(report.stale)
    if violations and findings:
        for item in findings:
            violations.append(
                f"  detail: {item.path}:{item.line} raw `{_tool_wire(item.tool)}` via `{item.callee}`"
            )
    return violations


def _audit_call_node(
    rel_path: str,
    node: ast.Call,
    *,
    is_manifest: bool,
    is_transport_owner: bool,
) -> list[str]:
    violations: list[str] = []
    name = _dotted_name(node.func)
    if name in _FORBIDDEN_SYNC_CALLS:
        violations.append(
            f"{rel_path}:{node.lineno}: blocking call `{name}` is forbidden in migrated "
            "async tool module (soldr#5548)"
        )
    if not is_transport_owner and name in _RAW_ASYNC_SUBPROCESS_CALLS:
        violations.append(
            f"{rel_path}:{node.lineno}: raw `{name}` is confined to "
            f"`{ASYNC_TRANSPORT_OWNER}` (soldr#5548)"
        )
    if (
        is_manifest
        and isinstance(node.func, ast.Attribute)
        and node.func.attr in _BLOCKING_MANIFEST_ATTRS
    ):
        violations.append(
            f"{rel_path}:{node.lineno}: blocking `.resolve()` is forbidden inside pure "
            "manifest; defer via `deferred_trust_root` (soldr#5548)"
        )
    return violations


def _audit_client_class(rel_path: str, node: ast.ClassDef) -> list[str]:
    if not (node.name.startswith("Async") and node.name.endswith("Client")):
        return []
    violations: list[str] = []
    allowed_decorators = frozenset({"property", "classmethod", "staticmethod"})
    for item in node.body:
        if not isinstance(item, ast.FunctionDef) or item.name.startswith("_"):
            continue
        if _has_decorator(item, allowed_decorators):
            continue
        violations.append(
            f"{rel_path}:{item.lineno}: synchronous public method "
            f"`{node.name}.{item.name}` is forbidden; expose `async def {item.name}` "
            "(soldr#5548)"
        )
    return violations


def audit_python_async_source(rel_path: str, source: str) -> list[str]:
    """Audit one Python source file against the `#5548` async tool contract."""
    violations: list[str] = []
    if "# pyright: strict" not in source:
        violations.append(
            f"{rel_path}:1: migrated async module must declare `# pyright: strict` (soldr#5548)"
        )
    try:
        tree = ast.parse(source, filename=rel_path)
    except SyntaxError as exc:
        return [f"{rel_path}:{exc.lineno or 1}: syntax error: {exc.msg}"]

    is_manifest = rel_path.endswith("_manifest.py")
    is_transport_owner = rel_path == ASYNC_TRANSPORT_OWNER
    for node in ast.walk(tree):
        if isinstance(node, ast.Call):
            violations.extend(
                _audit_call_node(
                    rel_path,
                    node,
                    is_manifest=is_manifest,
                    is_transport_owner=is_transport_owner,
                )
            )
        elif isinstance(node, ast.ClassDef):
            violations.extend(_audit_client_class(rel_path, node))
    return violations


def migrated_async_files(root: Path = ROOT) -> list[Path]:
    """Return every migrated Python async tool module under ``root``."""
    files: list[Path] = []
    transport = root / ASYNC_TRANSPORT_OWNER
    if transport.is_file():
        files.append(transport)
    tools_dir = root / "ci" / "_tools"
    if tools_dir.is_dir():
        for path in sorted(tools_dir.glob("*.py")):
            if path.name.startswith(("async_", "_async_")):
                files.append(path)
    setup_soldr_dir = root / ".github" / "actions" / "setup-soldr"
    if setup_soldr_dir.is_dir():
        for path in sorted(setup_soldr_dir.glob("_bootstrap_*.py")):
            files.append(path)
    pkg_dir = root / "src" / "soldr"
    if pkg_dir.is_dir():
        for path in sorted(pkg_dir.glob("_soldr_*.py")):
            files.append(path)
    return files


def sealed_raw_subprocess_files(root: Path = ROOT) -> list[Path]:
    """Return every sealed standalone Python file banned from raw subprocesses (soldr#5725)."""
    files: list[Path] = []
    seen: set[Path] = set()
    for rel in SEALED_RAW_SUBPROCESS_FILES:
        path = root / rel
        if path.is_file() and path not in seen:
            seen.add(path)
            files.append(path)
    for rel_dir in SEALED_RAW_SUBPROCESS_DIRS:
        base = root / rel_dir
        if not base.is_dir():
            continue
        for path in sorted(base.rglob("*.py")):
            if _PYCACHE_DIRS.intersection(path.parts):
                continue
            if path.name.startswith("test_"):
                continue
            if path not in seen:
                seen.add(path)
                files.append(path)
    return files


@dataclass(frozen=True)
class _SealedScanPass:
    violations: tuple[str, ...]
    call_func_nodes: frozenset[int]


def _scan_sealed_calls_and_imports(rel_path: str, tree: ast.AST) -> _SealedScanPass:
    violations: list[str] = []
    call_func_nodes: set[int] = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Call):
            call_func_nodes.add(id(node.func))
            callee = _dotted_name(node.func)
            if callee is None:
                continue
            tail = callee.rsplit(".", 1)[-1]
            if (
                callee in _SEALED_FORBIDDEN_CALLS
                or tail in _SEALED_FORBIDDEN_ATTR_TAILS
            ):
                violations.append(
                    f"{rel_path}:{node.lineno}: raw subprocess call `{callee}` is "
                    "forbidden in sealed surface; route via typed async client (soldr#5725)"
                )
        elif isinstance(node, ast.ImportFrom):
            for alias in node.names:
                if alias.name in _SEALED_FORBIDDEN_ATTR_TAILS:
                    violations.append(
                        f"{rel_path}:{node.lineno}: importing `{alias.name}` is "
                        "forbidden in sealed surface; route via typed async client (soldr#5725)"
                    )
    return _SealedScanPass(
        violations=tuple(violations),
        call_func_nodes=frozenset(call_func_nodes),
    )


def scan_sealed_raw_subprocess_source(rel_path: str, source: str) -> list[str]:
    """AST-scan one sealed Python file for raw ``subprocess.*`` / ``run_captured`` usage."""
    try:
        tree = ast.parse(source, filename=rel_path)
    except SyntaxError as exc:
        return [f"{rel_path}:{exc.lineno or 1}: syntax error: {exc.msg}"]

    first_pass = _scan_sealed_calls_and_imports(rel_path, tree)
    violations: list[str] = list(first_pass.violations)
    for node in ast.walk(tree):
        if id(node) in first_pass.call_func_nodes:
            continue
        if isinstance(node, ast.Name) and node.id in _SEALED_FORBIDDEN_ATTR_TAILS:
            violations.append(
                f"{rel_path}:{node.lineno}: raw `{node.id}` reference is forbidden in "
                "sealed surface; route via typed async client (soldr#5725)"
            )
        elif (
            isinstance(node, ast.Attribute)
            and node.attr in _SEALED_FORBIDDEN_ATTR_TAILS
        ):
            violations.append(
                f"{rel_path}:{node.lineno}: raw `{node.attr}` reference is forbidden in "
                "sealed surface; route via typed async client (soldr#5725)"
            )
    return sorted(set(violations))


def check_sealed_raw_subprocess_tree(root: Path = ROOT) -> list[str]:
    """Enforce zero raw ``subprocess.*`` / ``run_captured`` calls in sealed surfaces."""
    violations: list[str] = []
    for path in sealed_raw_subprocess_files(root):
        rel = path.relative_to(root).as_posix()
        source = path.read_text(encoding="utf-8")
        violations.extend(scan_sealed_raw_subprocess_source(rel, source))
    return violations


def check_tree(root: Path = ROOT) -> list[str]:
    """Run async boundary audit, 0/0 raw git/gh AST ban, and sealed subprocess ban."""
    violations: list[str] = []
    for path in migrated_async_files(root):
        rel = path.relative_to(root).as_posix()
        source = path.read_text(encoding="utf-8")
        violations.extend(audit_python_async_source(rel, source))
    violations.extend(check_raw_git_gh_tree(root))
    violations.extend(check_sealed_raw_subprocess_tree(root))
    return violations


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=(
            "Enforce Python async typed-command boundary and 0/0 raw git/gh AST ban "
            "(soldr#5548, soldr#5659)."
        )
    )
    parser.add_argument("--root", type=Path, default=ROOT)
    args = parser.parse_args(argv)
    violations = check_tree(args.root)
    if violations:
        print(
            "async-tool-boundary guard: FAIL (soldr#5548, soldr#5659)", file=sys.stderr
        )
        for item in violations:
            print(f"  - {item}", file=sys.stderr)
        return 1
    checked_async = len(migrated_async_files(args.root))
    checked_prod = len(production_python_files(args.root))
    print(
        f"async-tool-boundary guard: ok ({checked_async} migrated async module(s), "
        f"{checked_prod} production file(s) scanned, 0/0 raw git/gh)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
