#!/usr/bin/env python3
"""Indirect process-launch inventory, central Tool Registry validation,
bidirectional ratchet, and 5-root ToolManifest/PlatformManifest boundary gate
(soldr#5521, soldr#5524, soldr#5716, meta soldr#5511).

Runs in the fast `guards` lane (before runner allocation for heavy Rust jobs)
and enforces four independent invariants:

1. **Python indirect process launches (AST):**
   - `os.system`, `os.popen`, `os.exec*` (pinned at 0).
   - `subprocess.*(..., shell=True)` (pinned at 0).
   - Indirect shell/interpreter argv (`sh`, `bash`, `dash`, `zsh`, `cmd`,
     `powershell`, `pwsh`, `env`, `python -c` / `sys.executable -c`) passed
     directly or via single-hop local variables to `subprocess.*` / helper
     launchers (bidirectional zero-slack per-file baseline).

2. **Rust production indirect launches & raw registered fixed-tool invocations:**
   - Indirect shell/interpreter launches in `crates/*/src/**/*.rs` outside
     `#[cfg(test)]` items and the designated explicit shell passthrough owner
     `crates/soldr-platform/src/platform/ops/shell.rs` (bidirectional baseline).
   - Unknown fixed executables or launches of any registered alias in
     `crates/soldr-core/src/core/tools/registry.json` outside its declared
     owner(s) (soldr#5512, soldr#5716; bidirectional zero-slack baseline).

3. **ToolManifest / PlatformManifest boundary across all 5 Rust tool roots:**
   - `crates/soldr-core/src/core/tools`
   - `crates/soldr-cache/src/cache_lib/tools`
   - `crates/soldr-fetch/src/fetch/tools`
   - `crates/soldr-cli-build/src/tools`
   - `crates/soldr-platform/src/platform/ops`

4. **Central Tool Registry integrity (`crates/soldr-core/src/core/tools/registry.json`):**
   - Unique canonical IDs, zero alias/stem collisions, owner & fixture existence,
     1:1 manifest completeness across all 5 Rust roots + Python CI adapters,
     cross-platform Windows alias rule, `FORBIDDEN_FIXED_TOOLS` 1:1 parity, and
     `soldr-platform` leaf dependency direction.

Usage:
    soldr lint --check --only guards
    uv run --no-project python .github/scripts/indirect_launch_ratchet.py --inventory
    uv run --no-project --python 3.13 python .github/scripts/indirect_launch_ratchet.py --report
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import ast
import functools
import importlib.util
import json
import re
import sys
from collections import Counter
from collections.abc import Callable, Iterator
from dataclasses import dataclass
from enum import Enum
from pathlib import Path, PurePosixPath
from typing import NamedTuple, Protocol, TypedDict, cast

_SCRIPT_ROOT = Path(__file__).resolve().parent
if str(_SCRIPT_ROOT) not in sys.path:
    sys.path.insert(0, str(_SCRIPT_ROOT))  # pyright: ignore[reportSysPathMutation]

from _launch_inventory import (  # noqa: E402
    Launch,
    python_launches,
    rust_launches,
    shell_launches,
)


class _ToolEntryLike(Protocol):
    @property
    def id(self) -> str: ...
    @property
    def owner_module(self) -> str: ...
    def owns_source_path(self, rel_path: str) -> bool: ...


class _RegistryLike(Protocol):
    @property
    def tools(self) -> tuple[_ToolEntryLike, ...]: ...


class _ForbiddenAliasIndexLike(Protocol):
    def lookup(self, basename_lower: str) -> _ToolEntryLike | None: ...


class _ToolRegistryGuardLike(Protocol):
    REGISTRY_REL: Path

    def load_registry(self, repo_root: Path) -> _RegistryLike: ...
    def build_fixed_alias_index(self, reg: object) -> _ForbiddenAliasIndexLike: ...
    def validate_registry_against_workspace(
        self, reg: object, repo_root: Path
    ) -> list[str]: ...
    def audit_tool_manifest_boundary(
        self,
        tools_root: Path,
        strip_cfg_test_fn: Callable[[str], str],
        mask_fn: Callable[[str], str],
    ) -> list[str]: ...
    def audit_platform_ops_root(
        self,
        ops_root: Path,
        strip_cfg_test_fn: Callable[[str], str],
        mask_fn: Callable[[str], str],
    ) -> list[str]: ...
    def audit_all_tool_roots(
        self,
        repo_root: Path,
        tool_manifest_roots: tuple[Path, ...],
        platform_ops_root: Path,
        strip_cfg_test_fn: Callable[[str], str],
        mask_fn: Callable[[str], str],
    ) -> list[str]: ...


def _load_tool_registry_guard() -> _ToolRegistryGuardLike:
    script_path = Path(__file__).resolve().parent / "tool_registry_guard.py"
    spec = importlib.util.spec_from_file_location(
        "soldr_tool_registry_guard_internal", script_path
    )
    if spec is None or spec.loader is None:
        raise ImportError(f"cannot load {script_path}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return cast(_ToolRegistryGuardLike, module)


tool_registry_guard = _load_tool_registry_guard()

REPO_ROOT = Path(__file__).resolve().parents[2]
PY_PRODUCTION_DIRS = (
    "src",
    "ci",
    ".github/scripts",
    ".github/actions/setup-soldr",
    "tools",
    ".claude/hooks",
    ".claude/skills",
    "bench",
)
PY_PRODUCTION_EXTRA_FILES: tuple[str, ...] = ("push",)
EXEMPT_SHELL_OWNER = "crates/soldr-platform/src/platform/ops/shell.rs"
GIT_TOOL_OWNER_PREFIX = "crates/soldr-core/src/core/tools/git/"
TOOLS_ROOT_REL = Path("crates/soldr-core/src/core/tools")
TOOL_MANIFEST_ROOTS: tuple[Path, ...] = (
    Path("crates/soldr-core/src/core/tools"),
    Path("crates/soldr-cache/src/cache_lib/tools"),
    Path("crates/soldr-fetch/src/fetch/tools"),
    Path("crates/soldr-cli-build/src/tools"),
)
PLATFORM_OPS_ROOT_REL = Path("crates/soldr-platform/src/platform/ops")

# Exact bidirectional zero-slack baselines (all zeroed in soldr#5663, generalized
# to all registered fixed tools in soldr#5716). Never raise.
PY_INDIRECT_BASELINE: dict[str, int] = {}

RUST_INDIRECT_BASELINE: dict[str, int] = {}

RUST_RAW_REGISTERED_TOOL_BASELINE: dict[str, int] = {}
RUST_RAW_GIT_BASELINE: dict[str, int] = RUST_RAW_REGISTERED_TOOL_BASELINE

SHELL_EXECUTABLES: frozenset[str] = frozenset(
    {
        "sh",
        "bash",
        "dash",
        "zsh",
        "cmd",
        "cmd.exe",
        "powershell",
        "powershell.exe",
        "pwsh",
        "pwsh.exe",
        "env",
    }
)
PYTHON_EXECUTABLES: frozenset[str] = frozenset(
    {"python", "python3", "python.exe", "python3.exe", "py"}
)
GIT_EXECUTABLES: frozenset[str] = frozenset({"git", "git.exe"})
PY_EXEC_CALLEES: frozenset[str] = frozenset(
    {
        "subprocess.run",
        "subprocess.Popen",
        "subprocess.call",
        "subprocess.check_call",
        "subprocess.check_output",
        "Popen",
        "run",
        "run_captured",
        "_run_captured_process",
        "run_streaming",
        "execute_async",
        "_run",
        "run_cmd",
        "run_command",
    }
)
OS_INDIRECT_CALLEES: frozenset[str] = frozenset(
    {
        "os.system",
        "os.popen",
        "os.execl",
        "os.execle",
        "os.execlp",
        "os.execlpe",
        "os.execv",
        "os.execve",
        "os.execvp",
        "os.execvpe",
    }
)
PY_INTERP_VAR_NAMES: frozenset[str] = frozenset(
    {"python", "python_exe", "py", "py_exe"}
)
SHELL_KW_NAMES: frozenset[str] = frozenset({"shell"})
ARGV_KW_NAMES: frozenset[str] = frozenset({"args", "argv", "cmd", "command"})
SYS_MODULE_NAMES: frozenset[str] = frozenset({"sys"})
EXECUTABLE_ATTRS: frozenset[str] = frozenset({"executable"})
STR_CAST_NAMES: frozenset[str] = frozenset({"str"})
DASH_C_FLAGS: frozenset[str] = frozenset({"-c"})
MANIFEST_EXACT_NAMES: frozenset[str] = frozenset(
    {"manifest.rs", "manifest_tests.rs", "manifest_conformance_tests.rs"}
)
FIXTURE_EXACT_NAMES: frozenset[str] = frozenset({"fixture.rs"})
EXCLUDED_RUST_DIR_NAMES: frozenset[str] = frozenset({"tests", "target"})
RUST_SHELL_VAR_TOKENS: tuple[str, ...] = ("powershell", "pwsh", "cmd_exe", "shell")
RUST_COMMAND_CTORS: tuple[str, ...] = (
    "Command::new(",
    "ManagedCommand::new(",
    "CommandSpec::new(",
)
RUST_ARGV_METHODS: tuple[str, ...] = (".arg(", ".args(", "::arg(", "::args(")
RUST_ESCAPE_IDENTS: tuple[str, ...] = ("extra_args", "raw_args")
RUST_DASH_C_LITERAL = '"-c"'
MANIFEST_IMPL_TOKEN = "ToolManifest for "
MANIFEST_RENDER_TOKEN = "fn render("
GOLDEN_TEST_ATTR = "#[test]"
GOLDEN_RENDER_TOKENS: tuple[str, ...] = (".render(", "render_")
GOLDEN_ASSERT_TOKENS: tuple[str, ...] = ("get_args", "args_of", "get_program")

_CFG_TEST_LINE_RE = re.compile(r"^\s*#\[cfg\((?:test|all\([^)]*\btest\b[^)]*\))\)\]")
_MOD_DECL_RE = re.compile(
    r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*;"
)


class Language(Enum):
    PYTHON = "python"
    RUST = "rust"
    SHELL = "shell"
    WORKFLOW = "workflow"


class FindingKind(Enum):
    PY_OS_INDIRECT = "py-os-indirect"
    PY_SHELL_TRUE = "py-shell-true"
    PY_INDIRECT_ARGV = "py-indirect-argv"
    RUST_INDIRECT_LAUNCH = "rust-indirect-launch"
    RUST_RAW_REGISTERED_TOOL = "rust-raw-registered-tool"
    RUST_UNREGISTERED_TOOL = "rust-unregistered-tool"
    WORKFLOW_TOOL = "workflow-tool"
    PY_RAW_TOOL = "py-raw-tool"
    RUST_RAW_GIT = "rust-raw-registered-tool"


@dataclass(frozen=True)
class Finding:
    path: str
    line: int
    language: Language
    kind: FindingKind
    detail: str
    replacement: str


@dataclass(frozen=True)
class RatchetResult:
    exceeded: tuple[str, ...]
    stale: tuple[str, ...]


@dataclass(frozen=True)
class LocalArgvBinding:
    name: str
    classification: str


@dataclass(frozen=True)
class ScopeLocals:
    bindings: tuple[LocalArgvBinding, ...]

    def lookup(self, name: str) -> str | None:
        for binding in reversed(self.bindings):
            if binding.name == name:
                return binding.classification
        return None


# stringly: edge
def _wire_lang(lang: Language) -> str:
    return lang.value


# stringly: edge
def _wire_kind(kind: FindingKind) -> str:
    return kind.value


def _callee_name(node: ast.expr) -> str:
    if isinstance(node, ast.Name):
        return node.id
    if isinstance(node, ast.Attribute) and isinstance(node.value, ast.Name):
        return f"{node.value.id}.{node.attr}"
    return ""


def _literal_str(node: ast.expr) -> str | None:
    if isinstance(node, ast.Constant) and isinstance(node.value, str):
        return node.value
    return None


def _basename_lower(program: str) -> str:
    return PurePosixPath(program.replace("\\", "/")).name.lower()


def _is_python_expr(node: ast.expr) -> bool:
    lit = _literal_str(node)
    if lit is not None:
        base = _basename_lower(lit)
        return base in PYTHON_EXECUTABLES or base.startswith("python3.")
    if isinstance(node, ast.Attribute) and isinstance(node.value, ast.Name):
        return node.value.id in SYS_MODULE_NAMES and node.attr in EXECUTABLE_ATTRS
    if isinstance(node, ast.Name):
        return node.id in PY_INTERP_VAR_NAMES
    if (
        isinstance(node, ast.Call)
        and isinstance(node.func, ast.Name)
        and node.func.id in STR_CAST_NAMES
        and len(node.args) == 1
    ):
        return _is_python_expr(node.args[0])
    return False


def _classify_py_argv(node: ast.expr) -> str | None:
    if not isinstance(node, (ast.List, ast.Tuple)) or not node.elts:
        return None
    first = node.elts[0]
    first_lit = _literal_str(first)
    rest_lits = [_literal_str(elt) for elt in node.elts[1:6]]
    if first_lit is not None:
        base = _basename_lower(first_lit)
        if base in SHELL_EXECUTABLES:
            return f"shell:{base}"
    if _is_python_expr(first):
        if any(tok is not None and tok in DASH_C_FLAGS for tok in rest_lits):
            return "python:-c"
    return None


def _has_shell_true_kwarg(call: ast.Call) -> bool:
    for kw in call.keywords:
        if (
            kw.arg is not None
            and kw.arg in SHELL_KW_NAMES
            and isinstance(kw.value, ast.Constant)
            and kw.value.value is True
        ):
            return True
    return False


def _scan_python_call(
    rel_path: str,
    node: ast.Call,
    locals_scope: ScopeLocals,
) -> list[Finding]:
    name = _callee_name(node.func)
    if name in OS_INDIRECT_CALLEES:
        return [
            Finding(
                path=rel_path,
                line=node.lineno,
                language=Language.PYTHON,
                kind=FindingKind.PY_OS_INDIRECT,
                detail=name,
                replacement="typed direct subprocess.run([...], shell=False)",
            )
        ]
    if name not in PY_EXEC_CALLEES:
        return []

    found: list[Finding] = []
    if _has_shell_true_kwarg(node):
        found.append(
            Finding(
                path=rel_path,
                line=node.lineno,
                language=Language.PYTHON,
                kind=FindingKind.PY_SHELL_TRUE,
                detail=f"{name}(shell=True)",
                replacement="direct argv list with shell=False",
            )
        )
    candidates: list[ast.expr] = list(node.args)
    for kw in node.keywords:
        if (kw.arg is not None and kw.arg in ARGV_KW_NAMES) or isinstance(
            kw.value, (ast.List, ast.Tuple)
        ):
            candidates.append(kw.value)
    for candidate in candidates:
        classified = _classify_py_argv(candidate)
        if classified is None and isinstance(candidate, ast.Name):
            classified = locals_scope.lookup(candidate.id)
        if classified is not None:
            found.append(
                Finding(
                    path=rel_path,
                    line=node.lineno,
                    language=Language.PYTHON,
                    kind=FindingKind.PY_INDIRECT_ARGV,
                    detail=f"{name}({classified})",
                    replacement="typed direct executable invocation without shell/-c wrapper",
                )
            )
            break
    return found


def _scope_local_assignments(
    scope: ast.Module | ast.FunctionDef | ast.AsyncFunctionDef,
) -> ScopeLocals:
    body: list[ast.stmt] = scope.body
    bindings: list[LocalArgvBinding] = []
    for stmt in body:
        if (
            isinstance(stmt, ast.Assign)
            and len(stmt.targets) == 1
            and isinstance(stmt.targets[0], ast.Name)
        ):
            classified = _classify_py_argv(stmt.value)
            if classified is not None:
                bindings.append(
                    LocalArgvBinding(
                        name=stmt.targets[0].id,
                        classification=classified,
                    )
                )
    return ScopeLocals(bindings=tuple(bindings))


_PY_LAUNCH_TOKEN = re.compile(
    r"subprocess|run_captured|checked_output|run_command|run_cmd|run_streaming|execute_async|\b_?run\s*\("
)


def scan_python_source(
    rel_path: str,
    source: str,
    *,
    forbidden_index: _ForbiddenAliasIndexLike | None = None,
) -> list[Finding]:
    """AST-scan one Python file for indirect process launches."""
    tree = ast.parse(source, filename=rel_path)
    seen: set[Finding] = set()
    scopes: list[ast.Module | ast.FunctionDef | ast.AsyncFunctionDef] = [tree]
    for node in ast.walk(tree):
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
            scopes.append(node)

    for scope in scopes:
        locals_map = _scope_local_assignments(scope)
        for node in ast.walk(scope):
            if isinstance(node, ast.Call):
                for item in _scan_python_call(rel_path, node, locals_map):
                    seen.add(item)

    index = forbidden_index or _default_forbidden_alias_index()
    indirect_lines = {
        item.line for item in seen if item.kind is FindingKind.PY_INDIRECT_ARGV
    }
    for site in python_launches(tree) if _PY_LAUNCH_TOKEN.search(source) else ():
        if site.executable is None or site.line in indirect_lines:
            continue
        base = _basename_lower(site.executable)
        entry = index.lookup(base)
        if entry is None or not entry.owns_source_path(rel_path):
            seen.add(
                Finding(
                    rel_path,
                    site.line,
                    Language.PYTHON,
                    FindingKind.PY_RAW_TOOL,
                    f"raw-tool:{base} ({site.operation})",
                    _replacement(entry, site.operation),
                )
            )

    return sorted(
        seen, key=lambda item: (item.line, _wire_kind(item.kind), item.detail)
    )


def _skip_cfg_test_item(lines: list[str], start: int) -> int:
    total = len(lines)
    j = start + 1
    while j < total:
        stripped = lines[j].strip()
        if stripped.startswith("#[") or not stripped or stripped.startswith("//"):
            j += 1
            continue
        break
    depth = 0
    saw_brace = False
    while j < total:
        code_part = lines[j].split("//", 1)[0]
        depth += code_part.count("{") - code_part.count("}")
        if "{" in code_part:
            saw_brace = True
        j += 1
        if saw_brace and depth <= 0:
            break
        if not saw_brace and ";" in code_part:
            break
    return j


def _strip_rust_cfg_test_items(source: str) -> str:
    """Remove `#[cfg(test)]` items while preserving 1-based line numbers."""
    lines = source.splitlines(keepends=True)
    out: list[str] = []
    i = 0
    total = len(lines)
    while i < total:
        if _CFG_TEST_LINE_RE.match(lines[i]):
            end = _skip_cfg_test_item(lines, i)
            out.extend(["\n"] * (end - i))
            i = end
        else:
            out.append(lines[i])
            i += 1
    return "".join(out)


def _skip_rust_block_comment(source: str, start: int, out: list[str]) -> int:
    length = len(source)
    depth = 1
    out.append("  ")
    i = start + 2
    while i < length and depth > 0:
        pair = source[i : i + 2]
        if pair == "/*":
            depth += 1
            out.append("  ")
            i += 2
        elif pair == "*/":
            depth -= 1
            out.append("  ")
            i += 2
        else:
            out.append("\n" if source[i] == "\n" else " ")
            i += 1
    return i


def _skip_rust_string(source: str, start: int, out: list[str]) -> int:
    length = len(source)
    out.append(" ")
    i = start + 1
    while i < length:
        if source[i] == "\\" and i + 1 < length:
            out.append(" ")
            out.append("\n" if source[i + 1] == "\n" else " ")
            i += 2
            continue
        ch = source[i]
        out.append("\n" if ch == "\n" else " ")
        i += 1
        if ch == '"':
            break
    return i


def _mask_rust_comments_and_strings(source: str) -> str:
    """Mask Rust comments and string literals while preserving newlines."""
    length = len(source)
    out: list[str] = []
    i = 0
    while i < length:
        pair = source[i : i + 2]
        if pair == "//":
            while i < length and source[i] != "\n":
                out.append(" ")
                i += 1
        elif pair == "/*":
            i = _skip_rust_block_comment(source, i, out)
        elif source[i] == '"':
            i = _skip_rust_string(source, i, out)
        else:
            out.append(source[i])
            i += 1
    return "".join(out)


def parse_git_status(tool: str, operation: str) -> bool:
    return tool == "git" and operation == "status"


def _replacement(entry: _ToolEntryLike | None, operation: str) -> str:
    if entry is None:
        return "unregistered executable: add an owning typed manifest, operations and tests to tools/registry.json"
    if parse_git_status(entry.id, operation):
        return f"Git::new(root).worktree_state() via {entry.owner_module}"
    return f"typed manifest `{entry.owner_module}`"


@functools.lru_cache(maxsize=1)
def _default_forbidden_alias_index() -> _ForbiddenAliasIndexLike:
    reg = tool_registry_guard.load_registry(REPO_ROOT)
    return tool_registry_guard.build_fixed_alias_index(reg)


def _classify_rust_ctor_arg(
    rel_path: str,
    lineno: int,
    site: Launch,
    window: str,
    check_indirect: bool,
    forbidden_index: _ForbiddenAliasIndexLike,
) -> Finding | None:
    arg0 = site.expression
    if site.executable is not None:
        base = _basename_lower(site.executable)
        if check_indirect and base in SHELL_EXECUTABLES:
            return Finding(
                path=rel_path,
                line=lineno,
                language=Language.RUST,
                kind=FindingKind.RUST_INDIRECT_LAUNCH,
                detail=f"shell:{base}",
                replacement="typed ToolManifest or explicit soldr-platform ShellCommand",
            )
        if (
            check_indirect
            and base in PYTHON_EXECUTABLES
            and RUST_DASH_C_LITERAL in window
        ):
            return Finding(
                path=rel_path,
                line=lineno,
                language=Language.RUST,
                kind=FindingKind.RUST_INDIRECT_LAUNCH,
                detail=f"python:-c ({base})",
                replacement="typed script/helper without inline -c",
            )
        entry = forbidden_index.lookup(base)
        if entry is None:
            return Finding(
                rel_path,
                lineno,
                Language.RUST,
                FindingKind.RUST_UNREGISTERED_TOOL,
                f"raw-tool:{base} ({site.operation})",
                _replacement(None, site.operation),
            )
        if not entry.owns_source_path(rel_path):
            return Finding(
                path=rel_path,
                line=lineno,
                language=Language.RUST,
                kind=FindingKind.RUST_RAW_REGISTERED_TOOL,
                detail=f"raw-tool:{base} (registered `{entry.id}`)",
                replacement=_replacement(entry, site.operation),
            )
        return None
    if check_indirect and any(tok in arg0.lower() for tok in RUST_SHELL_VAR_TOKENS):
        return Finding(
            path=rel_path,
            line=lineno,
            language=Language.RUST,
            kind=FindingKind.RUST_INDIRECT_LAUNCH,
            detail=f"shell-var:{arg0}",
            replacement="typed ToolManifest or explicit soldr-platform ShellCommand",
        )
    return None


_CONSTRUCTOR = re.compile(r"\b(?:Command|ManagedCommand|CommandSpec)\s*(?:::|as\s)")


def scan_rust_source(
    rel_path: str,
    source: str,
    *,
    forbidden_index: _ForbiddenAliasIndexLike | None = None,
) -> list[Finding]:
    """Scan one Rust production source file for indirect launches & raw registered fixed tools."""
    if "Command" not in source or not _CONSTRUCTOR.search(source):
        return []
    prod = _strip_rust_cfg_test_items(source)
    lines = prod.splitlines()
    findings: list[Finding] = []
    check_indirect = rel_path != EXEMPT_SHELL_OWNER
    active_index = (
        forbidden_index
        if forbidden_index is not None
        else _default_forbidden_alias_index()
    )

    for site in rust_launches(prod, _mask_rust_comments_and_strings(prod)):
        idx = site.line - 1
        window = " ".join(lines[idx : idx + 5])
        finding = _classify_rust_ctor_arg(
            rel_path, site.line, site, window, check_indirect, active_index
        )
        if finding is not None:
            findings.append(finding)
    return findings


def audit_tool_manifest_boundary(tools_root: Path) -> list[str]:
    """Verify #5524 ToolManifest boundary under one Rust tool root."""
    return tool_registry_guard.audit_tool_manifest_boundary(
        tools_root, _strip_rust_cfg_test_items, _mask_rust_comments_and_strings
    )


def audit_platform_ops_root(ops_root: Path) -> list[str]:
    """Verify #5660 PlatformManifest boundary under `crates/soldr-platform/src/platform/ops/`."""
    return tool_registry_guard.audit_platform_ops_root(
        ops_root, _strip_rust_cfg_test_items, _mask_rust_comments_and_strings
    )


def audit_all_tool_roots(repo_root: Path) -> list[str]:
    """Verify ToolManifest / PlatformManifest boundaries across all 5 Rust tool roots (soldr#5716)."""
    return tool_registry_guard.audit_all_tool_roots(
        repo_root,
        TOOL_MANIFEST_ROOTS,
        PLATFORM_OPS_ROOT_REL,
        _strip_rust_cfg_test_items,
        _mask_rust_comments_and_strings,
    )


def evaluate_ratchet(
    actual: dict[str, int],
    baseline: dict[str, int],
    label: str,
) -> RatchetResult:
    exceeded: list[str] = []
    stale: list[str] = []
    for path, count in sorted(actual.items()):
        expected = baseline.get(path, 0)
        if count > expected:
            exceeded.append(
                f"  {path}: found {count} {label} site(s) (baseline: {expected})"
            )
        elif count < expected:
            stale.append(
                f"  {path}: found {count} {label} site(s), below baseline {expected} "
                f"— lower `{path!r}: {expected}` to `{count}`"
            )
    for path, expected in sorted(baseline.items()):
        if expected > 0 and path not in actual:
            stale.append(
                f"  {path}: baseline expects {expected} {label} site(s) but found 0 "
                "— remove stale entry"
            )
    return RatchetResult(exceeded=tuple(exceeded), stale=tuple(stale))


def is_python_production_file(rel: str) -> bool:
    if rel.startswith("bench/"):
        return True
    name = PurePosixPath(rel).name
    return not (name.startswith("test_") or name.endswith("_test.py"))


def is_rust_production_file(rel: str) -> bool:
    if "/src/" not in f"/{rel}" and not rel.endswith("/build.rs"):
        return False
    if rel.endswith("_tests.rs") or rel.endswith("/tests.rs"):
        return False
    return EXCLUDED_RUST_DIR_NAMES.isdisjoint(rel.split("/"))


def _source_files(repo_root: Path) -> Iterator[Path]:
    for base in (
        "ci",
        "tools",
        "bench",
        ".github/scripts",
        "src",
        "tests",
        "crates",
        "perf",
        ".github/workflows",
        ".github/actions",
    ):
        folder = repo_root / base
        for p in sorted(folder.rglob("*")):
            if (
                p.is_file()
                and not p.is_symlink()
                and not set(p.relative_to(repo_root).parts).intersection(
                    {"target", ".venv", ".git", "node_modules", "__pycache__"}
                )
            ):
                yield p
    yield from (
        p for p in sorted(repo_root.iterdir()) if p.is_file() and not p.is_symlink()
    )


def _language(path: Path) -> Language | None:
    if path.suffix == ".rs":
        return Language.RUST
    if path.suffix == ".py":
        return Language.PYTHON
    if path.suffix == ".sh":
        return Language.SHELL
    if path.suffix in {".yml", ".yaml"} and ".github" in path.parts:
        return Language.WORKFLOW
    if not path.suffix:
        with path.open("rb") as handle:
            shebang = handle.readline(256)
        if shebang.startswith(b"#!"):
            if b"python" in shebang:
                return Language.PYTHON
            if b"sh" in shebang:
                return Language.SHELL
    return None


def _launch_sites(language: Language, source: str) -> Iterator[Launch]:
    if language is Language.PYTHON:
        yield from python_launches(ast.parse(source))
    elif language is Language.RUST:
        if "Command" in source:
            yield from rust_launches(source, _mask_rust_comments_and_strings(source))
    else:
        yield from shell_launches(source, workflow=language is Language.WORKFLOW)


class Disposition(Enum):
    ADAPTER = "typed-adapter"
    RAW = "untyped-policy-caller"
    FIXTURE = "integration-fixture"
    SYNTHETIC = "synthetic-test-data"
    PASSTHROUGH = "typed-passthrough"
    REVIEW = "unresolved-review"


def _disposition(
    rel: str, site: Launch, entry: _ToolEntryLike | None, test: bool
) -> Disposition:
    if entry is not None and entry.owns_source_path(rel):
        return Disposition.ADAPTER
    if test:
        if site.executable and _basename_lower(site.executable).startswith(
            ("fake-", "mock-")
        ):
            return Disposition.SYNTHETIC
        return Disposition.FIXTURE
    if (
        site.executable is None
        and rel == "crates/soldr-core/src/core/tools/passthrough/manifest.rs"
    ):
        return Disposition.PASSTHROUGH
    if entry is not None:
        return Disposition.RAW
    return Disposition.REVIEW


class InventorySite(TypedDict):
    path: str
    line: int
    language: str
    executable: str
    operation: str
    tool: str
    owner: str
    disposition: str
    replacement: str


class FamilyTotal(TypedDict):
    tool: str
    owner: str
    sites: int


# stringly: edge
def _wire_disposition(status: Disposition) -> str:
    return status.value


def parse_test_path(path: Path) -> bool:
    return (
        "tests" in path.parts
        or path.name.startswith("test_")
        or path.name == "tests.rs"
        or path.name.endswith(("_tests.rs", "_test.py"))
    )


def inventory(repo_root: Path) -> Iterator[InventorySite | FamilyTotal]:
    """Deterministic JSONL source inventory, including reviewed families with no hits."""
    reg = tool_registry_guard.load_registry(repo_root)
    index = tool_registry_guard.build_fixed_alias_index(reg)
    counts: Counter[str] = Counter()
    for path in _source_files(repo_root):
        lang = _language(path)
        if lang is None:
            continue
        rel = path.relative_to(repo_root).as_posix()
        source = path.read_text(encoding="utf-8", errors="replace")
        test_file = parse_test_path(path.relative_to(repo_root))
        production = (
            _strip_rust_cfg_test_items(source).splitlines()
            if lang is Language.RUST
            else []
        )
        for site in _launch_sites(lang, source):
            entry = (
                index.lookup(_basename_lower(site.executable))
                if site.executable
                else None
            )
            if entry:
                counts[entry.id] += 1
            test = test_file or (
                bool(production)
                and site.line <= len(production)
                and not production[site.line - 1].strip()
            )
            status = _disposition(rel, site, entry, test)
            yield {
                "path": rel,
                "line": site.line,
                "language": _wire_lang(lang),
                "executable": site.executable or site.expression,
                "operation": site.operation,
                "tool": entry.id if entry else "",
                "owner": entry.owner_module if entry else "",
                "disposition": _wire_disposition(status),
                "replacement": _replacement(entry, site.operation)
                if status in (Disposition.RAW, Disposition.REVIEW)
                else "",
            }
    for entry in sorted(reg.tools, key=lambda item: item.id):
        yield {"tool": entry.id, "owner": entry.owner_module, "sites": counts[entry.id]}


WORKFLOW_ENTRYPOINTS = frozenset({"python", "python3", "uv", "soldr"})


def _workflow_findings(
    rel: str, source: str, index: _ForbiddenAliasIndexLike
) -> Iterator[Finding]:
    """Block folded raw process steps. Multi-command blocks remain in the inventory."""
    lines = source.splitlines()
    for site in shell_launches(source, workflow=True):
        if not site.executable:
            continue
        base = _basename_lower(site.executable)
        entry = index.lookup(base)
        opener = lines[site.line - 1]
        if not re.match(r"^\s*(?:-\s+)?run:", opener):
            continue
        if base in WORKFLOW_ENTRYPOINTS:
            continue
        if base in GIT_EXECUTABLES or re.search(r"run:\s*>", opener):
            yield Finding(
                rel,
                site.line,
                Language.WORKFLOW,
                FindingKind.WORKFLOW_TOOL,
                f"raw-tool:{base} ({site.operation})",
                _replacement(entry, site.operation),
            )


def collect_repo_findings(repo_root: Path) -> list[Finding]:
    findings: list[Finding] = []
    reg_path = repo_root / tool_registry_guard.REGISTRY_REL
    forbidden_index = (
        tool_registry_guard.build_fixed_alias_index(
            tool_registry_guard.load_registry(repo_root)
        )
        if reg_path.is_file()
        else _default_forbidden_alias_index()
    )
    for py_dir in PY_PRODUCTION_DIRS:
        base = repo_root / py_dir
        if not base.is_dir():
            continue
        for path in sorted(base.rglob("*.py")):
            rel = path.relative_to(repo_root).as_posix()
            if is_python_production_file(rel):
                findings.extend(
                    scan_python_source(
                        rel,
                        path.read_text(encoding="utf-8", errors="replace"),
                        forbidden_index=forbidden_index,
                    )
                )

    for extra in sorted(repo_root.iterdir()):
        if (
            extra.is_file()
            and not extra.suffix
            and (
                extra.name in PY_PRODUCTION_EXTRA_FILES
                or _language(extra) is Language.PYTHON
            )
        ):
            findings.extend(
                scan_python_source(
                    extra.name,
                    extra.read_text(encoding="utf-8"),
                    forbidden_index=forbidden_index,
                )
            )

    for path in sorted((repo_root / ".github/workflows").glob("*.y*ml")):
        findings.extend(
            _workflow_findings(
                path.relative_to(repo_root).as_posix(),
                path.read_text(encoding="utf-8"),
                forbidden_index,
            )
        )
    crates_dir = repo_root / "crates"
    for path in sorted(
        (*crates_dir.glob("*/src/**/*.rs"), *crates_dir.glob("*/build.rs"))
    ):
        rel = path.relative_to(repo_root).as_posix()
        if is_rust_production_file(rel):
            findings.extend(
                scan_rust_source(
                    rel,
                    path.read_text(encoding="utf-8", errors="replace"),
                    forbidden_index=forbidden_index,
                )
            )
    return findings


def _collect_failures(
    findings: list[Finding],
    py_counts: Counter[str],
    rust_indirect_counts: Counter[str],
    rust_registered_tool_counts: Counter[str],
) -> list[str]:
    failures: list[str] = []
    for item in findings:
        if item.kind in (
            FindingKind.RUST_UNREGISTERED_TOOL,
            FindingKind.PY_RAW_TOOL,
            FindingKind.WORKFLOW_TOOL,
        ):
            failures.append(
                f"Fixed executable ownership (soldr#5521): {item.path}:{item.line} `{item.detail}` -> {item.replacement}"
            )
        if item.kind in (FindingKind.PY_OS_INDIRECT, FindingKind.PY_SHELL_TRUE):
            failures.append(
                f"Forbidden Python shell launch (zero tolerance, soldr#5521): "
                f"{item.path}:{item.line} `{item.detail}` -> {item.replacement}"
            )
    for label, actual_map, baseline in (
        ("Python indirect launch", dict(py_counts), PY_INDIRECT_BASELINE),
        ("Rust indirect launch", dict(rust_indirect_counts), RUST_INDIRECT_BASELINE),
        (
            "Rust raw registered fixed-tool launch",
            dict(rust_registered_tool_counts),
            RUST_RAW_REGISTERED_TOOL_BASELINE,
        ),
    ):
        res = evaluate_ratchet(actual_map, baseline, label)
        if res.exceeded:
            extra_sites = [
                f"  {item.path}:{item.line} `{item.detail}` -> {item.replacement}"
                for item in findings
                if item.kind is FindingKind.RUST_RAW_REGISTERED_TOOL
            ]
            detail_block = (
                "\n" + "\n".join(extra_sites)
                if label.startswith("Rust raw registered") and extra_sites
                else ""
            )
            failures.append(
                f"{label} ratchet exceeded (soldr#5521, soldr#5716):\n"
                + "\n".join(res.exceeded)
                + detail_block
            )
        if res.stale:
            failures.append(
                f"{label} bidirectional ratchet has stale baseline entries (soldr#5521, soldr#5716):\n"
                + "\n".join(res.stale)
            )
    manifest_violations = audit_all_tool_roots(REPO_ROOT)
    if manifest_violations:
        failures.append(
            "ToolManifest / PlatformManifest 5-root boundary violated (soldr#5524, soldr#5660, soldr#5716):\n"
            + "\n".join(f"  {v}" for v in manifest_violations)
        )
    reg = tool_registry_guard.load_registry(REPO_ROOT)
    registry_violations = tool_registry_guard.validate_registry_against_workspace(
        reg, REPO_ROOT
    )
    if registry_violations:
        failures.append(
            "Central Tool Registry validation failed (soldr#5716):\n"
            + "\n".join(f"  {v}" for v in registry_violations)
        )
    return failures


class _CliArgs(NamedTuple):
    report: bool
    inventory: bool


def parse_cli_args(parser: argparse.ArgumentParser, argv: list[str] | None) -> _CliArgs:
    raw = parser.parse_args(argv)
    return _CliArgs(report=raw.report, inventory=raw.inventory)


def main(
    argv: list[str] | None = None,
    *,
    collect: Callable[[Path], list[Finding]] | None = None,
) -> int:
    # `collect` is read at call time; CI passes none and gets the real scan.
    scan = collect_repo_findings if collect is None else collect
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--report",
        action="store_true",
        help="Print deterministic inventory of all detected sites and exit 0.",
    )
    parser.add_argument(
        "--inventory",
        action="store_true",
        help="Print all launch sites and per-family totals as JSON Lines.",
    )
    args = parse_cli_args(parser, argv)
    if args.inventory:
        for record in inventory(REPO_ROOT):
            print(json.dumps(record, sort_keys=True))
        return 0

    findings = scan(REPO_ROOT)
    if args.report:
        for item in findings:
            print(
                f"{item.path}:{item.line}  {_wire_lang(item.language)}  "
                f"{_wire_kind(item.kind)}  {item.detail}  -> {item.replacement}"
            )
        return 0

    py_counts = Counter(
        item.path for item in findings if item.kind is FindingKind.PY_INDIRECT_ARGV
    )
    rust_indirect_counts = Counter(
        item.path for item in findings if item.kind is FindingKind.RUST_INDIRECT_LAUNCH
    )
    rust_tool_counts = Counter(
        item.path
        for item in findings
        if item.kind is FindingKind.RUST_RAW_REGISTERED_TOOL
    )

    failures = _collect_failures(
        findings, py_counts, rust_indirect_counts, rust_tool_counts
    )
    if failures:
        print(
            "indirect-launch, ToolRegistry & 5-root ToolManifest guard failed:",
            file=sys.stderr,
        )
        for block in failures:
            print(block, file=sys.stderr)
        return 1

    print(
        "indirect-launch, ToolRegistry & 5-root ToolManifest guard passed: "
        f"py-indirect={sum(py_counts.values())} "
        f"rust-indirect={sum(rust_indirect_counts.values())} "
        f"rust-raw-registered-tools={sum(rust_tool_counts.values())} "
        "tool-manifest-violations=0 registry-violations=0"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
