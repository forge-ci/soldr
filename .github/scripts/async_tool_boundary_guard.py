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
from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path, PurePosixPath
from typing import NamedTuple

_SCRIPTS_DIR = Path(__file__).resolve().parent
if str(_SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPTS_DIR))  # pyright: ignore[reportSysPathMutation]

from _async_tool_classifier import (  # noqa: E402  # pylint: disable=wrong-import-position
    CI_ONLY_TOOLS,
    CI_SCRIPTS_PREFIXES,
    LocalArgvBinding,
    RawToolKind,
    ScopeBindings,
    classify_argv_expr,
    classify_program_expr,
    classify_program_literal,
    dotted_name,
    has_docker_cli_switch_flag,
    iter_scope_nodes,
    lookup_binding,
    unwrap_sequence_cast,
)

_LocalArgvBinding = LocalArgvBinding
_ScopeBindings = ScopeBindings
_classify_argv_expr = classify_argv_expr
_classify_program_expr = classify_program_expr
_classify_program_literal = classify_program_literal
_dotted_name = dotted_name
_has_docker_cli_switch_flag = has_docker_cli_switch_flag
_iter_scope_nodes = iter_scope_nodes
_lookup_binding = lookup_binding
_unwrap_sequence_cast = unwrap_sequence_cast

ROOT = Path(__file__).resolve().parents[2]
ASYNC_TRANSPORT_OWNER = "src/soldr/_async_process.py"
RAW_TOOL_SCAN_DIRS: tuple[str, ...] = (
    "src",
    "ci",
    ".github/scripts",
    ".github/actions/setup-soldr",
    "tools",
    ".claude/hooks",
    ".claude/skills",
    "bench",
)
RAW_TOOL_EXTRA_FILES: tuple[str, ...] = ("push",)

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

# Bidirectional zero-slack baselines for raw `git`, `gh`, `docker`,
# `archive` (`tar`/`zstd`), `binutils` (`readelf`/`ldd`/`otool`/`file`/
# `objcopy`/`strip`), and `host-ops` (`du`/`sudo`) subprocess calls outside
# `ci/_tools/*_manifest.py`. Pinned at 0/0 (soldr#5659, soldr#5717, soldr#5721).
RAW_GIT_BASELINE: dict[str, int] = {}
RAW_GH_BASELINE: dict[str, int] = {}
RAW_DOCKER_BASELINE: dict[str, int] = {}
RAW_ARCHIVE_BASELINE: dict[str, int] = {}
RAW_BINUTILS_BASELINE: dict[str, int] = {}
RAW_HOST_OPS_BASELINE: dict[str, int] = {}
RAW_SOLDR_BASELINE: dict[str, int] = {}
RAW_UV_BASELINE: dict[str, int] = {}
RAW_PROOFT_BASELINE: dict[str, int] = {}
RAW_AZ_BASELINE: dict[str, int] = {}
RAW_JSIGN_BASELINE: dict[str, int] = {}
RAW_MATURIN_BASELINE: dict[str, int] = {}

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
        "_run_captured_process",
        "run_streaming",
        "checked_output",
        "execute_async",
        "execute_pipeline_async",
        "count_stdout_bytes_async",
        "AsyncCommandStream.spawn",
        "runner",
        "_run",
        "_run_to_file",
        "_run_small",
        "_run_measured",
        "_call",
        "_checked",
        "run_cmd",
        "run_cli",
        "run_json",
        "run_command",
        "run_tool",
        "proc.run_captured",
    }
)

_SUBPROCESS_ARGV_ATTR_TAILS: frozenset[str] = frozenset(
    {
        "run_captured",
        "_run_captured_process",
        "run_streaming",
        "checked_output",
        "execute_async",
        "execute_pipeline_async",
        "count_stdout_bytes_async",
    }
)

_EXEC_VARARG_CALLEES: frozenset[str] = frozenset(
    {
        "asyncio.create_subprocess_exec",
        "create_subprocess_exec",
    }
)

_ARGS_KW_NAMES: frozenset[str] = frozenset({"args", "argv", "cmd", "command"})
_PYCACHE_DIRS: frozenset[str] = frozenset({"__pycache__"})


@dataclass(frozen=True)
class RawToolFinding:
    """One detected raw external CLI subprocess call outside manifests."""

    path: str
    line: int
    tool: RawToolKind
    callee: str


@dataclass(frozen=True)
class RatchetReport:
    """Bidirectional zero-slack ratchet verdict."""

    exceeded: tuple[str, ...]
    stale: tuple[str, ...]


def _has_decorator(node: ast.FunctionDef, names: frozenset[str]) -> bool:
    for dec in node.decorator_list:
        dotted = _dotted_name(dec)
        if dotted in names:
            return True
    return False


def _is_argv_exec_callee(
    name: str, extra_callees: frozenset[str] = frozenset()
) -> bool:
    if name in _SUBPROCESS_ARGV_CALLEES or name in extra_callees:
        return True
    tail = name.rsplit(".", 1)[-1]
    return tail in _SUBPROCESS_ARGV_ATTR_TAILS


def _iter_argv_candidate_exprs(call: ast.Call) -> list[ast.expr]:
    candidates: list[ast.expr] = list(call.args)
    for kw in call.keywords:
        if kw.arg is not None and kw.arg in _ARGS_KW_NAMES:
            candidates.append(kw.value)
        elif isinstance(kw.value, (ast.List, ast.Tuple)):
            candidates.append(kw.value)
    return candidates


@dataclass(frozen=True)
class _ParamDefault:
    name: str
    expr: ast.expr


@dataclass(frozen=True)
class _BoundScope:
    scope: ast.AST
    bindings: _ScopeBindings


def _param_default_bindings(
    scope: ast.FunctionDef | ast.AsyncFunctionDef,
    base_program: tuple[_LocalArgvBinding, ...],
) -> _ScopeBindings:
    argv_bindings: list[_LocalArgvBinding] = []
    program_bindings: list[_LocalArgvBinding] = list(base_program)
    exec_callees: set[str] = set()

    pos_params = [*scope.args.posonlyargs, *scope.args.args]
    pos_defaults = scope.args.defaults
    offset = len(pos_params) - len(pos_defaults)
    pairs: list[_ParamDefault] = [
        _ParamDefault(name=pos_params[offset + idx].arg, expr=default)
        for idx, default in enumerate(pos_defaults)
    ]
    for kw_param, kw_default in zip(
        scope.args.kwonlyargs, scope.args.kw_defaults, strict=True
    ):
        if kw_default is not None:
            pairs.append(_ParamDefault(name=kw_param.arg, expr=kw_default))

    for item in pairs:
        default_dotted = _dotted_name(item.expr)
        if default_dotted is not None and _is_argv_exec_callee(default_dotted):
            exec_callees.add(item.name)
            continue
        prog = _classify_program_expr(item.expr, tuple(program_bindings))
        if prog is not None:
            program_bindings.append(_LocalArgvBinding(name=item.name, tool=prog))
            continue
        argv_tool = _classify_argv_expr(item.expr, tuple(program_bindings))
        if argv_tool is not None:
            argv_bindings.append(_LocalArgvBinding(name=item.name, tool=argv_tool))
    return _ScopeBindings(
        argv=tuple(argv_bindings),
        program=tuple(program_bindings),
        exec_callees=frozenset(exec_callees),
    )


def _classify_function_return_tool(
    node: ast.FunctionDef | ast.AsyncFunctionDef,
    inherited: _ScopeBindings,
) -> RawToolKind | None:
    fn_bindings = _scope_bindings(node, inherited=inherited)
    for sub in ast.walk(node):
        if isinstance(sub, ast.Return) and sub.value is not None:
            hit = _classify_argv_expr(sub.value, fn_bindings.program)
            if hit is not None:
                return hit
            if isinstance(sub.value, (ast.List, ast.Tuple)) and sub.value.elts:
                nested = _classify_argv_expr(sub.value.elts[0], fn_bindings.program)
                if nested is not None:
                    return nested
            if isinstance(sub.value, ast.Name):
                hit = _lookup_binding(fn_bindings.argv, sub.value.id)
                if hit is not None:
                    return hit
    return None


def _module_func_bindings(
    tree: ast.Module, module_bindings: _ScopeBindings
) -> tuple[_LocalArgvBinding, ...]:
    bindings: list[_LocalArgvBinding] = []
    for stmt in tree.body:
        if isinstance(stmt, (ast.FunctionDef, ast.AsyncFunctionDef)):
            tool = _classify_function_return_tool(stmt, module_bindings)
            if tool is not None:
                bindings.append(_LocalArgvBinding(name=stmt.name, tool=tool))
    return tuple(bindings)


def _classify_expr_with_bindings(
    node: ast.expr,
    bindings: _ScopeBindings,
    func_bindings: tuple[_LocalArgvBinding, ...],
    *,
    allow_program_expr: bool,
) -> RawToolKind | None:
    node = _unwrap_sequence_cast(node)
    if isinstance(node, ast.Starred):
        return _classify_expr_with_bindings(
            node.value,
            bindings,
            func_bindings,
            allow_program_expr=allow_program_expr,
        )
    hit = _classify_argv_expr(node, bindings.program)
    if hit is not None:
        return hit
    if isinstance(node, ast.Name):
        hit = _lookup_binding(bindings.argv, node.id)
        if hit is not None:
            return hit
        if allow_program_expr:
            return _lookup_binding(bindings.program, node.id)
        return None
    if isinstance(node, ast.Call):
        fn_name = _dotted_name(node.func)
        if fn_name is not None:
            return _lookup_binding(func_bindings, fn_name)
    if allow_program_expr:
        return _classify_program_literal(node)
    return None


@dataclass(frozen=True)
class _AssignBinding:
    name: str
    value: ast.expr


def _extract_assign_target_value(stmt: ast.AST) -> _AssignBinding | None:
    if (
        isinstance(stmt, ast.Assign)
        and len(stmt.targets) == 1
        and isinstance(stmt.targets[0], ast.Name)
    ):
        return _AssignBinding(name=stmt.targets[0].id, value=stmt.value)
    if (
        isinstance(stmt, ast.AnnAssign)
        and isinstance(stmt.target, ast.Name)
        and stmt.value is not None
    ):
        return _AssignBinding(name=stmt.target.id, value=stmt.value)
    return None


def _collect_loop_argv_bindings(
    nodes: list[ast.AST],
    argv_bindings: list[_LocalArgvBinding],
    program_bindings: list[_LocalArgvBinding],
    func_bindings: tuple[_LocalArgvBinding, ...],
) -> None:
    for sub in nodes:
        if isinstance(sub, ast.For):
            loop_target, loop_iter = sub.target, sub.iter
        elif isinstance(sub, ast.comprehension):
            loop_target, loop_iter = sub.target, sub.iter
        else:
            continue
        if not isinstance(loop_target, ast.Name):
            continue
        iter_tool = _classify_expr_with_bindings(
            loop_iter,
            _ScopeBindings(tuple(argv_bindings), tuple(program_bindings)),
            func_bindings,
            allow_program_expr=False,
        )
        if iter_tool is None and isinstance(loop_iter, (ast.List, ast.Tuple)):
            for elt in loop_iter.elts:
                iter_tool = _classify_argv_expr(elt, tuple(program_bindings))
                if iter_tool is not None:
                    break
        if iter_tool is not None:
            argv_bindings.append(_LocalArgvBinding(name=loop_target.id, tool=iter_tool))


def _scope_bindings(
    scope: ast.AST,
    *,
    inherited: _ScopeBindings | None = None,
    func_bindings: tuple[_LocalArgvBinding, ...] = (),
) -> _ScopeBindings:
    base_argv = list(inherited.argv) if inherited is not None else []
    base_program = list(inherited.program) if inherited is not None else []
    base_exec: set[str] = (
        set(inherited.exec_callees) if inherited is not None else set()
    )
    if isinstance(scope, (ast.FunctionDef, ast.AsyncFunctionDef)):
        param_bound = _param_default_bindings(scope, tuple(base_program))
        argv_bindings = [*base_argv, *param_bound.argv]
        program_bindings = list(param_bound.program)
        base_exec.update(param_bound.exec_callees)
    else:
        argv_bindings = base_argv
        program_bindings = base_program

    nodes = _iter_scope_nodes(scope)
    for stmt in nodes:
        pair = _extract_assign_target_value(stmt)
        if pair is None:
            continue
        target_name, value = pair.name, pair.value
        prog = _classify_program_expr(value, tuple(program_bindings))
        if prog is not None:
            program_bindings.append(_LocalArgvBinding(name=target_name, tool=prog))
            continue
        tool = _classify_argv_expr(value, tuple(program_bindings))
        if tool is None and isinstance(value, ast.Call):
            fn_name = _dotted_name(value.func)
            if fn_name is not None:
                tool = _lookup_binding(func_bindings, fn_name)
        if tool is not None:
            argv_bindings.append(_LocalArgvBinding(name=target_name, tool=tool))
    _collect_loop_argv_bindings(nodes, argv_bindings, program_bindings, func_bindings)
    return _ScopeBindings(
        argv=tuple(argv_bindings),
        program=tuple(program_bindings),
        exec_callees=frozenset(base_exec),
    )


def is_manifest_exempt_path(rel_path: str) -> bool:
    """Return True strictly for sealed manifest renderers under ``ci/_tools/``."""
    return rel_path.startswith("ci/_tools/") and rel_path.endswith("_manifest.py")


def is_production_scan_path(rel_path: str) -> bool:
    """Return True for production Python files (keeps ``ci/workspace_test.py``
    and runnable scripts under ``bench/``, including ``bench/test_darwin_symbols.py``)."""
    if rel_path.startswith("bench/"):
        return True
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
    bindings: _ScopeBindings,
    func_bindings: tuple[_LocalArgvBinding, ...] = (),
) -> RawToolFinding | None:
    callee = _dotted_name(node.func)
    if not callee:
        return None
    tool: RawToolKind | None = None
    if callee in _EXEC_VARARG_CALLEES and node.args:
        tool = _classify_program_expr(node.args[0], bindings.program)
        if tool is None and _has_docker_cli_switch_flag(node.args[1:]):
            tool = RawToolKind.DOCKER
    elif _is_argv_exec_callee(callee, bindings.exec_callees):
        for idx, candidate in enumerate(_iter_argv_candidate_exprs(node)):
            is_primary = idx == 0 or any(
                kw.arg in _ARGS_KW_NAMES and kw.value is candidate
                for kw in node.keywords
            )
            tool = _classify_expr_with_bindings(
                candidate,
                bindings,
                func_bindings,
                allow_program_expr=is_primary,
            )
            if tool is not None:
                break
        if tool is None and _has_docker_cli_switch_flag(node.args[1:]):
            tool = RawToolKind.DOCKER
    if tool is None:
        return None
    if tool in CI_ONLY_TOOLS and not rel_path.startswith(CI_SCRIPTS_PREFIXES):
        return None
    return RawToolFinding(path=rel_path, line=node.lineno, tool=tool, callee=callee)


def scan_raw_git_gh_source(rel_path: str, source: str) -> list[RawToolFinding]:
    """AST-scan one Python file for raw banned CLI invocations."""
    if is_manifest_exempt_path(rel_path):
        return []
    try:
        tree = ast.parse(source, filename=rel_path)
    except SyntaxError:
        return []

    base_module_bindings = _scope_bindings(tree)
    func_bindings = _module_func_bindings(tree, base_module_bindings)
    module_bindings = _scope_bindings(tree, func_bindings=func_bindings)
    seen: set[RawToolFinding] = set()
    scopes: list[_BoundScope] = [_BoundScope(scope=tree, bindings=module_bindings)]
    for node in ast.walk(tree):
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
            scopes.append(
                _BoundScope(
                    scope=node,
                    bindings=_scope_bindings(
                        node, inherited=module_bindings, func_bindings=func_bindings
                    ),
                )
            )

    for bound in scopes:
        for node in _iter_scope_nodes(bound.scope):
            if isinstance(node, ast.Call):
                hit = _scan_call_for_raw_tool(
                    rel_path, node, bound.bindings, func_bindings
                )
                if hit is not None:
                    seen.add(hit)
    return sorted(
        seen, key=lambda item: (item.line, _tool_wire(item.tool), item.callee)
    )


def evaluate_raw_tool_ratchet(
    actual: Mapping[str, int],
    baseline: Mapping[str, int],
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
    for rel_file in RAW_TOOL_EXTRA_FILES:
        extra = root / rel_file
        if extra.is_file():
            files.append(extra)
    return files


def check_raw_git_gh_tree(
    root: Path = ROOT,
    *,
    git_baseline: dict[str, int] | None = None,
    gh_baseline: dict[str, int] | None = None,
    docker_baseline: dict[str, int] | None = None,
    archive_baseline: dict[str, int] | None = None,
    binutils_baseline: dict[str, int] | None = None,
    host_ops_baseline: dict[str, int] | None = None,
    soldr_baseline: dict[str, int] | None = None,
    uv_baseline: dict[str, int] | None = None,
    prooft_baseline: dict[str, int] | None = None,
    az_baseline: dict[str, int] | None = None,
    jsign_baseline: dict[str, int] | None = None,
    maturin_baseline: dict[str, int] | None = None,
) -> list[str]:
    """Enforce the bidirectional 0/0 raw tool AST bans (soldr#5659, #5717, #5727)."""
    findings: list[RawToolFinding] = []
    for path in production_python_files(root):
        rel = path.relative_to(root).as_posix()
        source = path.read_text(encoding="utf-8")
        findings.extend(scan_raw_git_gh_source(rel, source))

    def _check_one(
        tool: RawToolKind, override: dict[str, int] | None, default: dict[str, int]
    ) -> list[str]:
        active = default if override is None else override
        counts: Counter[str] = Counter(
            item.path for item in findings if item.tool is tool
        )
        report = evaluate_raw_tool_ratchet(counts, active, _tool_wire(tool))
        return [*report.exceeded, *report.stale]

    violations: list[str] = [
        *_check_one(RawToolKind.GIT, git_baseline, RAW_GIT_BASELINE),
        *_check_one(RawToolKind.GH, gh_baseline, RAW_GH_BASELINE),
        *_check_one(RawToolKind.DOCKER, docker_baseline, RAW_DOCKER_BASELINE),
        *_check_one(RawToolKind.ARCHIVE, archive_baseline, RAW_ARCHIVE_BASELINE),
        *_check_one(RawToolKind.BINUTILS, binutils_baseline, RAW_BINUTILS_BASELINE),
        *_check_one(RawToolKind.HOST_OPS, host_ops_baseline, RAW_HOST_OPS_BASELINE),
        *_check_one(RawToolKind.SOLDR, soldr_baseline, RAW_SOLDR_BASELINE),
        *_check_one(RawToolKind.UV, uv_baseline, RAW_UV_BASELINE),
        *_check_one(RawToolKind.PROOFT, prooft_baseline, RAW_PROOFT_BASELINE),
        *_check_one(RawToolKind.AZ, az_baseline, RAW_AZ_BASELINE),
        *_check_one(RawToolKind.JSIGN, jsign_baseline, RAW_JSIGN_BASELINE),
        *_check_one(RawToolKind.MATURIN, maturin_baseline, RAW_MATURIN_BASELINE),
    ]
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
    if node.name.startswith("_") or not node.name.endswith("Client"):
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
            "(soldr#5548, soldr#5723)"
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


_TOOLS_WORKER_EXEMPT: frozenset[str] = frozenset({"_release_probe_worker.py"})


def migrated_async_files(root: Path = ROOT) -> list[Path]:
    """Return every Python async tool module under ``root`` (all ``ci/_tools/*.py``
    except standalone subprocess worker ``_release_probe_worker.py``; soldr#5723)."""
    files: list[Path] = []
    transport = root / ASYNC_TRANSPORT_OWNER
    if transport.is_file():
        files.append(transport)
    pipeline = root / "src" / "soldr" / "_async_pipeline.py"
    if pipeline.is_file():
        files.append(pipeline)
    tools_dir = root / "ci" / "_tools"
    if tools_dir.is_dir():
        for path in sorted(tools_dir.glob("*.py")):
            if path.name in _TOOLS_WORKER_EXEMPT:
                continue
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


@dataclass(frozen=True)
class _RegistryEntryAst:
    manifest_module: str
    client_module: str
    client_classes: tuple[str, ...]
    line: int


def _extract_str_literal(node: ast.expr) -> str | None:
    if isinstance(node, ast.Constant) and isinstance(node.value, str):
        return node.value
    return None


def _extract_str_tuple(node: ast.expr) -> tuple[str, ...] | None:
    if not isinstance(node, (ast.Tuple, ast.List)):
        return None
    out: list[str] = []
    for elt in node.elts:
        val = _extract_str_literal(elt)
        if val is None:
            return None
        out.append(val)
    return tuple(out)


@dataclass(frozen=True)
class _ParsedToolRegistry:
    entries: tuple[_RegistryEntryAst, ...]
    errors: tuple[str, ...]


def _find_tool_registry_expr(tree: ast.Module) -> ast.expr | None:
    for stmt in tree.body:
        if isinstance(stmt, ast.AnnAssign) and isinstance(stmt.target, ast.Name):
            if stmt.target.id == "TOOL_REGISTRY":
                return stmt.value
        elif (
            isinstance(stmt, ast.Assign)
            and len(stmt.targets) == 1
            and isinstance(stmt.targets[0], ast.Name)
            and stmt.targets[0].id == "TOOL_REGISTRY"
        ):
            return stmt.value
    return None


# stringly: edge
def _parse_registry_call(elt: ast.expr) -> _RegistryEntryAst | str:
    if not isinstance(elt, ast.Call):
        return (
            f"ci/_tools/__init__.py:{elt.lineno}: "
            "TOOL_REGISTRY element must be RegisteredTool(...)"
        )
    kw_map = {kw.arg: kw.value for kw in elt.keywords if kw.arg is not None}
    manifest_mod = (
        _extract_str_literal(kw_map["manifest_module"])
        if "manifest_module" in kw_map
        else None
    )
    client_mod = (
        _extract_str_literal(kw_map["client_module"])
        if "client_module" in kw_map
        else None
    )
    client_cls = (
        _extract_str_tuple(kw_map["client_classes"])
        if "client_classes" in kw_map
        else None
    )
    if manifest_mod is None or client_mod is None or client_cls is None:
        return (
            f"ci/_tools/__init__.py:{elt.lineno}: RegisteredTool must specify literal "
            "manifest_module, client_module, and client_classes"
        )
    return _RegistryEntryAst(
        manifest_module=manifest_mod,
        client_module=client_mod,
        client_classes=client_cls,
        line=elt.lineno,
    )


def _parse_tool_registry_ast(init_path: Path) -> _ParsedToolRegistry:
    source = init_path.read_text(encoding="utf-8")
    try:
        tree = ast.parse(source, filename=str(init_path))
    except SyntaxError as exc:
        return _ParsedToolRegistry(
            entries=(),
            errors=(
                f"ci/_tools/__init__.py:{exc.lineno or 1}: syntax error: {exc.msg}",
            ),
        )
    val = _find_tool_registry_expr(tree)
    if val is None:
        return _ParsedToolRegistry(
            entries=(),
            errors=(
                "ci/_tools/__init__.py: missing TOOL_REGISTRY definition (soldr#5723)",
            ),
        )
    if not isinstance(val, (ast.Tuple, ast.List)):
        return _ParsedToolRegistry(
            entries=(),
            errors=(
                "ci/_tools/__init__.py: TOOL_REGISTRY must be a tuple of RegisteredTool",
            ),
        )
    entries: list[_RegistryEntryAst] = []
    errors: list[str] = []
    for elt in val.elts:
        parsed = _parse_registry_call(elt)
        if isinstance(parsed, str):
            errors.append(parsed)
        else:
            entries.append(parsed)
    return _ParsedToolRegistry(entries=tuple(entries), errors=tuple(errors))


def _public_client_classes(path: Path) -> set[str]:
    try:
        tree = ast.parse(path.read_text(encoding="utf-8"), filename=str(path))
    except SyntaxError:
        return set()
    return {
        node.name
        for node in tree.body
        if isinstance(node, ast.ClassDef)
        and not node.name.startswith("_")
        and node.name.endswith("Client")
    }


@dataclass(frozen=True)
class _RegisteredClient:
    module: str
    name: str


def _audit_registry_entries(
    root: Path,
    entries: tuple[_RegistryEntryAst, ...],
    violations: list[str],
) -> set[_RegisteredClient]:
    registered_clients: set[_RegisteredClient] = set()
    for entry in entries:
        if not (root / entry.manifest_module).is_file():
            violations.append(
                f"ci/_tools/__init__.py:{entry.line}: TOOL_REGISTRY manifest_module "
                f"`{entry.manifest_module}` does not exist (soldr#5723)"
            )
        client_path = root / entry.client_module
        if not client_path.is_file():
            violations.append(
                f"ci/_tools/__init__.py:{entry.line}: TOOL_REGISTRY client_module "
                f"`{entry.client_module}` does not exist (soldr#5723)"
            )
            continue
        actual_classes = _public_client_classes(client_path)
        for cls_name in entry.client_classes:
            if cls_name not in actual_classes:
                violations.append(
                    f"ci/_tools/__init__.py:{entry.line}: TOOL_REGISTRY lists `{cls_name}` "
                    f"in `{entry.client_module}` but class was not found (soldr#5723)"
                )
            registered_clients.add(_RegisteredClient(entry.client_module, cls_name))
    return registered_clients


def check_tool_registry_completeness(root: Path = ROOT) -> list[str]:
    """Verify ``ci/_tools/__init__.py:TOOL_REGISTRY`` matches every client module (soldr#5723)."""
    tools_dir = root / "ci" / "_tools"
    if not tools_dir.is_dir():
        return []
    init_path = tools_dir / "__init__.py"
    if not init_path.is_file():
        return [
            "ci/_tools/__init__.py: missing package __init__.py with TOOL_REGISTRY (soldr#5723)"
        ]
    parsed = _parse_tool_registry_ast(init_path)
    violations = list(parsed.errors)
    registered_clients = _audit_registry_entries(root, parsed.entries, violations)
    for path in sorted(tools_dir.glob("*.py")):
        if path.name in _TOOLS_WORKER_EXEMPT or path.name == "__init__.py":
            continue
        classes = _public_client_classes(path)
        if not classes:
            continue
        rel = path.relative_to(root).as_posix()
        missing = sorted(
            name
            for name in classes
            if _RegisteredClient(rel, name) not in registered_clients
        )
        if missing:
            violations.append(
                f"{rel}: public client class(es) {', '.join(missing)} not registered in "
                "ci/_tools/__init__.py:TOOL_REGISTRY (soldr#5723)"
            )
    return violations


def check_tree(root: Path = ROOT) -> list[str]:
    """Run async boundary audit, TOOL_REGISTRY audit, 0/0 raw git/gh AST ban, and sealed subprocess ban."""
    violations: list[str] = []
    for path in migrated_async_files(root):
        rel = path.relative_to(root).as_posix()
        source = path.read_text(encoding="utf-8")
        violations.extend(audit_python_async_source(rel, source))
    violations.extend(check_tool_registry_completeness(root))
    violations.extend(check_raw_git_gh_tree(root))
    violations.extend(check_sealed_raw_subprocess_tree(root))
    return violations


class CliArgs(NamedTuple):
    root: Path


def parse_cli(argv: list[str] | None = None) -> CliArgs:
    parser = argparse.ArgumentParser(
        description=(
            "Enforce Python async typed-command boundary and 0/0 raw git/gh AST ban "
            "(soldr#5548, soldr#5659)."
        )
    )
    parser.add_argument("--root", type=Path, default=ROOT)
    raw = parser.parse_args(argv)
    return CliArgs(root=raw.root)


def main(argv: list[str] | None = None) -> int:
    args = parse_cli(argv)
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
        f"{checked_prod} production file(s) scanned, "
        "0/0 raw git/gh/docker/archive/binutils/host-ops/soldr/uv/prooft/az/jsign/maturin)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
