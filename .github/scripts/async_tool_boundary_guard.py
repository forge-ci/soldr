#!/usr/bin/env python3
"""Fast PR AST guard enforcing the Python async typed-command boundary (soldr#5548).

Enforces for migrated Python async tool families (`ci/_tools/async_*.py`,
`ci/_tools/_async_transport.py`, and `src/soldr/_async_process.py`):

1. Every public method on migrated `Async*Client` classes (outside pure
   constructors, `@classmethod` factories, `@property` accessors, and dunder
   methods) MUST be `async def` — zero synchronous public command twins.
2. Zero synchronous subprocess launches (`subprocess.run`, `subprocess.Popen`,
   `subprocess.check_output`, `subprocess.check_call`, `subprocess.call`,
   `run_captured`, `checked_output`, `os.system`) or blocking `time.sleep`
   anywhere in migrated async tool modules.
3. Raw `asyncio.create_subprocess_exec` / `asyncio.create_subprocess_shell` is
   confined strictly to `src/soldr/_async_process.py` (never in clients or
   manifests).
4. Pure manifests (`ci/_tools/async_*_manifest.py`) perform zero blocking
   filesystem canonicalization (`.resolve()`) and zero subprocess calls.
5. Every migrated async module carries `# pyright: strict`.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import ast
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
ASYNC_TRANSPORT_OWNER = "src/soldr/_async_process.py"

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
    return files


def check_tree(root: Path = ROOT) -> list[str]:
    """Run the async tool boundary guard across every migrated Python module."""
    violations: list[str] = []
    for path in migrated_async_files(root):
        rel = path.relative_to(root).as_posix()
        source = path.read_text(encoding="utf-8")
        violations.extend(audit_python_async_source(rel, source))
    return violations


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Enforce Python async typed-command boundary (soldr#5548)."
    )
    parser.add_argument("--root", type=Path, default=ROOT)
    args = parser.parse_args(argv)
    violations = check_tree(args.root)
    if violations:
        print("async-tool-boundary guard: FAIL (soldr#5548)", file=sys.stderr)
        for item in violations:
            print(f"  - {item}", file=sys.stderr)
        return 1
    checked = len(migrated_async_files(args.root))
    print(f"async-tool-boundary guard: ok ({checked} migrated async module(s))")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
