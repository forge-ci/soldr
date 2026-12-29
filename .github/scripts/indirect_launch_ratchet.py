#!/usr/bin/env python3
"""Indirect process-launch inventory, bidirectional ratchet, and ToolManifest
boundary gate (soldr#5521, soldr#5524, meta soldr#5511).

Runs in the fast `guards` lane (before runner allocation for heavy Rust jobs)
and enforces three independent invariants:

1. **Python indirect process launches (AST):**
   - `os.system`, `os.popen`, `os.exec*` (pinned at 0).
   - `subprocess.*(..., shell=True)` (pinned at 0).
   - Indirect shell/interpreter argv (`sh`, `bash`, `dash`, `zsh`, `cmd`,
     `powershell`, `pwsh`, `env`, `python -c` / `sys.executable -c`) passed
     directly or via single-hop local variables to `subprocess.*` / helper
     launchers (bidirectional zero-slack per-file baseline).

2. **Rust production indirect launches & raw `git` invocations:**
   - Indirect shell/interpreter launches in `crates/*/src/**/*.rs` outside
     `#[cfg(test)]` items and the designated explicit shell passthrough owner
     `crates/soldr-platform/src/platform/ops/shell.rs` (bidirectional baseline).
   - Raw `git` launches outside `crates/soldr-core/src/core/tools/git/`
     (soldr#5512 residual tracking; bidirectional baseline).

3. **ToolManifest boundary (`crates/soldr-core/src/core/tools/<tool>/`):**
   - Every tool directory must be registered in `tools/mod.rs` and vice versa.
   - Every tool package must provide `manifest.rs` implementing `ToolManifest`
     with `fn render(` and golden argv tests.
   - Zero `Command::new(`, `ManagedCommand::new(`, `CommandSpec::new(`,
     `.arg(`, or `.args(` outside `manifest.rs` / `*_manifest.rs`.

Usage:
    uv run --no-project --python 3.13 python .github/scripts/indirect_launch_ratchet.py
    uv run --no-project --python 3.13 python .github/scripts/indirect_launch_ratchet.py --report
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import ast
import re
import sys
from collections import Counter
from dataclasses import dataclass
from enum import Enum
from pathlib import Path, PurePosixPath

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

# Exact bidirectional zero-slack baselines (all zeroed in soldr#5663).
# Never raise; new sites must use typed ToolManifest / ReleaseProbeManifest.
PY_INDIRECT_BASELINE: dict[str, int] = {}

RUST_INDIRECT_BASELINE: dict[str, int] = {}

RUST_RAW_GIT_BASELINE: dict[str, int] = {}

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
MANIFEST_EXACT_NAMES: frozenset[str] = frozenset({"manifest.rs", "manifest_tests.rs"})
FIXTURE_EXACT_NAMES: frozenset[str] = frozenset({"fixture.rs"})
EXCLUDED_RUST_DIR_NAMES: frozenset[str] = frozenset({"tests", "target"})
RUST_SHELL_VAR_TOKENS: tuple[str, ...] = ("powershell", "pwsh", "cmd_exe", "shell")
RUST_COMMAND_CTORS: tuple[str, ...] = (
    "Command::new(",
    "ManagedCommand::new(",
    "CommandSpec::new(",
)
RUST_ARGV_METHODS: tuple[str, ...] = (".arg(", ".args(")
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


class FindingKind(Enum):
    PY_OS_INDIRECT = "py-os-indirect"
    PY_SHELL_TRUE = "py-shell-true"
    PY_INDIRECT_ARGV = "py-indirect-argv"
    RUST_INDIRECT_LAUNCH = "rust-indirect-launch"
    RUST_RAW_GIT = "rust-raw-git"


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


def _is_ident_char(ch: str) -> bool:
    return ch.isalnum() or ord(ch) == 95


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


def _scope_local_assignments(scope: ast.AST) -> ScopeLocals:
    body: list[ast.stmt] = getattr(scope, "body", [])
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


def scan_python_source(rel_path: str, source: str) -> list[Finding]:
    """AST-scan one Python file for indirect process launches."""
    tree = ast.parse(source, filename=rel_path)
    seen: set[Finding] = set()
    scopes: list[ast.AST] = [tree]
    for node in ast.walk(tree):
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
            scopes.append(node)

    for scope in scopes:
        locals_map = _scope_local_assignments(scope)
        for node in ast.walk(scope):
            if isinstance(node, ast.Call):
                for item in _scan_python_call(rel_path, node, locals_map):
                    seen.add(item)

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


def _first_call_arg(after_open_paren: str) -> str:
    depth = 0
    in_str = False
    escaped = False
    for idx, ch in enumerate(after_open_paren):
        if in_str:
            escaped = (not escaped) and (ch == "\\")
            if not escaped and ch == '"':
                in_str = False
            continue
        if ch == '"':
            in_str = True
        elif ch in "([{":
            depth += 1
        elif ch in ")," and depth == 0:
            return after_open_paren[:idx].strip()
        elif ch in ")]}":
            depth = max(0, depth - 1)
    return after_open_paren.strip()


def _rust_ctor_first_args(code_line: str) -> list[str]:
    args: list[str] = []
    for ctor in RUST_COMMAND_CTORS:
        start = 0
        while True:
            pos = code_line.find(ctor, start)
            if pos < 0:
                break
            prev_ok = pos == 0 or not _is_ident_char(code_line[pos - 1])
            after = code_line[pos + len(ctor) :]
            if prev_ok:
                args.append(_first_call_arg(after))
            start = pos + len(ctor)
    return args


def _classify_rust_ctor_arg(
    rel_path: str,
    lineno: int,
    arg0: str,
    window: str,
    check_indirect: bool,
    check_git: bool,
) -> Finding | None:
    if len(arg0) >= 2 and arg0.startswith('"') and arg0.endswith('"'):
        base = _basename_lower(arg0[1:-1])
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
        if check_git and base in GIT_EXECUTABLES:
            return Finding(
                path=rel_path,
                line=lineno,
                language=Language.RUST,
                kind=FindingKind.RUST_RAW_GIT,
                detail=f"raw-git:{base}",
                replacement="soldr_core::core::tools::git::Git",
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


def scan_rust_source(rel_path: str, source: str) -> list[Finding]:
    """Scan one Rust production source file for indirect launches & raw git."""
    prod = _strip_rust_cfg_test_items(source)
    lines = prod.splitlines()
    findings: list[Finding] = []
    check_indirect = rel_path != EXEMPT_SHELL_OWNER
    check_git = not rel_path.startswith(GIT_TOOL_OWNER_PREFIX)

    for idx, line in enumerate(lines):
        code = line.split("//", 1)[0]
        window = " ".join(lines[idx : min(len(lines), idx + 5)])
        for arg0 in _rust_ctor_first_args(code):
            finding = _classify_rust_ctor_arg(
                rel_path, idx + 1, arg0, window, check_indirect, check_git
            )
            if finding is not None:
                findings.append(finding)
    return findings


def _is_manifest_filename(name: str) -> bool:
    return (
        name in MANIFEST_EXACT_NAMES
        or name.endswith("_manifest.rs")
        or name.endswith("_manifest_tests.rs")
    )


def _contains_standalone_token(line: str, token: str) -> bool:
    start = 0
    while True:
        pos = line.find(token, start)
        if pos < 0:
            return False
        if pos == 0 or not _is_ident_char(line[pos - 1]):
            return True
        start = pos + len(token)


def _contains_ident(line: str, ident: str) -> bool:
    start = 0
    while True:
        pos = line.find(ident, start)
        if pos < 0:
            return False
        left_ok = pos == 0 or not _is_ident_char(line[pos - 1])
        end = pos + len(ident)
        right_ok = end == len(line) or not _is_ident_char(line[end])
        if left_ok and right_ok:
            return True
        start = end


def _audit_tool_manifest_file(tool_name: str, tool_dir: Path) -> list[str]:
    manifest_path = tool_dir / "manifest.rs"
    if not manifest_path.is_file():
        return [
            f"tools/{tool_name}: missing required manifest.rs implementing ToolManifest (soldr#5524)"
        ]
    violations: list[str] = []
    manifest_text = manifest_path.read_text(encoding="utf-8")
    masked = _mask_rust_comments_and_strings(manifest_text)
    if MANIFEST_IMPL_TOKEN not in masked or MANIFEST_RENDER_TOKEN not in masked:
        violations.append(
            f"tools/{tool_name}/manifest.rs: must implement ToolManifest with fn render(...) (soldr#5524)"
        )
    test_corpus = manifest_text
    for sibling in sorted(tool_dir.glob("*manifest_tests.rs")):
        test_corpus += "\n" + sibling.read_text(encoding="utf-8")
    has_golden = (
        GOLDEN_TEST_ATTR in test_corpus
        and any(tok in test_corpus for tok in GOLDEN_RENDER_TOKENS)
        and any(tok in test_corpus for tok in GOLDEN_ASSERT_TOKENS)
    )
    if not has_golden:
        violations.append(
            f"tools/{tool_name}/manifest.rs: missing golden argv unit tests (soldr#5524)"
        )
    return violations


def _audit_tool_client_file(tools_root: Path, rs_file: Path) -> list[str]:
    rel = f"tools/{rs_file.relative_to(tools_root).as_posix()}"
    raw = rs_file.read_text(encoding="utf-8")
    is_fixture = rs_file.name in FIXTURE_EXACT_NAMES or rs_file.name.endswith(
        "_fixture.rs"
    )
    scoped = raw if is_fixture else _strip_rust_cfg_test_items(raw)
    masked_client = _mask_rust_comments_and_strings(scoped)
    violations: list[str] = []
    for lineno, line in enumerate(masked_client.splitlines(), 1):
        for ctor in RUST_COMMAND_CTORS:
            if _contains_standalone_token(line, ctor):
                violations.append(
                    f"{rel}:{lineno}: `{ctor}` forbidden outside manifest.rs / *_manifest.rs (soldr#5524)"
                )
        for method in RUST_ARGV_METHODS:
            if method in line:
                violations.append(
                    f"{rel}:{lineno}: `{method}` forbidden outside manifest.rs / *_manifest.rs (soldr#5524)"
                )
        for escape in RUST_ESCAPE_IDENTS:
            if _contains_ident(line, escape):
                violations.append(
                    f"{rel}:{lineno}: raw argv escape hatch `{escape}` forbidden in tool clients (soldr#5524)"
                )
    return violations


def audit_tool_manifest_boundary(tools_root: Path) -> list[str]:
    """Verify #5524 ToolManifest boundary under `crates/soldr-core/src/core/tools/`."""
    mod_rs = tools_root / "mod.rs"
    if not mod_rs.is_file():
        return [f"{tools_root}: missing tools/mod.rs"]

    masked_mod = _mask_rust_comments_and_strings(mod_rs.read_text(encoding="utf-8"))
    declared_mods = {
        match.group(1)
        for line in masked_mod.splitlines()
        if (match := _MOD_DECL_RE.match(line)) is not None
    }
    actual_dirs = sorted(entry.name for entry in tools_root.iterdir() if entry.is_dir())

    violations: list[str] = []
    for name in actual_dirs:
        if name not in declared_mods:
            violations.append(
                f"tools/{name}: orphaned tool directory not declared in tools/mod.rs (soldr#5521, #5524)"
            )
    for mod_name in sorted(declared_mods):
        if (
            not (tools_root / mod_name).is_dir()
            and not (tools_root / f"{mod_name}.rs").is_file()
        ):
            violations.append(
                f"tools/mod.rs: declares `mod {mod_name};` but no matching module exists (soldr#5521)"
            )

    for tool_name in actual_dirs:
        tool_dir = tools_root / tool_name
        violations.extend(_audit_tool_manifest_file(tool_name, tool_dir))
        for rs_file in sorted(tool_dir.rglob("*.rs")):
            if not _is_manifest_filename(rs_file.name):
                violations.extend(_audit_tool_client_file(tools_root, rs_file))
    return violations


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
    if "/src/" not in f"/{rel}":
        return False
    if rel.endswith("_tests.rs") or rel.endswith("/tests.rs"):
        return False
    return EXCLUDED_RUST_DIR_NAMES.isdisjoint(rel.split("/"))


def collect_repo_findings(repo_root: Path) -> list[Finding]:
    findings: list[Finding] = []
    for py_dir in PY_PRODUCTION_DIRS:
        base = repo_root / py_dir
        if not base.is_dir():
            continue
        for path in sorted(base.rglob("*.py")):
            rel = path.relative_to(repo_root).as_posix()
            if is_python_production_file(rel):
                findings.extend(
                    scan_python_source(
                        rel, path.read_text(encoding="utf-8", errors="replace")
                    )
                )

    for rel_file in PY_PRODUCTION_EXTRA_FILES:
        extra = repo_root / rel_file
        if extra.is_file():
            findings.extend(
                scan_python_source(
                    rel_file, extra.read_text(encoding="utf-8", errors="replace")
                )
            )

    crates_dir = repo_root / "crates"
    if crates_dir.is_dir():
        for path in sorted(crates_dir.glob("*/src/**/*.rs")):
            rel = path.relative_to(repo_root).as_posix()
            if is_rust_production_file(rel):
                findings.extend(
                    scan_rust_source(
                        rel, path.read_text(encoding="utf-8", errors="replace")
                    )
                )
    return findings


def _collect_failures(
    findings: list[Finding],
    py_counts: Counter[str],
    rust_indirect_counts: Counter[str],
    rust_git_counts: Counter[str],
) -> list[str]:
    failures: list[str] = []
    for item in findings:
        if item.kind in (FindingKind.PY_OS_INDIRECT, FindingKind.PY_SHELL_TRUE):
            failures.append(
                f"Forbidden Python shell launch (zero tolerance, soldr#5521): "
                f"{item.path}:{item.line} `{item.detail}` -> {item.replacement}"
            )
    for label, actual_map, baseline in (
        ("Python indirect launch", dict(py_counts), PY_INDIRECT_BASELINE),
        ("Rust indirect launch", dict(rust_indirect_counts), RUST_INDIRECT_BASELINE),
        ("Rust raw `git` launch", dict(rust_git_counts), RUST_RAW_GIT_BASELINE),
    ):
        res = evaluate_ratchet(actual_map, baseline, label)
        if res.exceeded:
            failures.append(
                f"{label} ratchet exceeded (soldr#5521):\n" + "\n".join(res.exceeded)
            )
        if res.stale:
            failures.append(
                f"{label} bidirectional ratchet has stale baseline entries (soldr#5521):\n"
                + "\n".join(res.stale)
            )
    tools_root = REPO_ROOT / TOOLS_ROOT_REL
    if tools_root.is_dir():
        manifest_violations = audit_tool_manifest_boundary(tools_root)
        if manifest_violations:
            failures.append(
                "ToolManifest boundary violated (soldr#5524):\n"
                + "\n".join(f"  {v}" for v in manifest_violations)
            )
    return failures


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--report",
        action="store_true",
        help="Print deterministic inventory of all detected sites and exit 0.",
    )
    args = parser.parse_args(argv)

    findings = collect_repo_findings(REPO_ROOT)
    if args.report:
        for item in findings:
            print(
                f"{item.path}:{item.line}  {_wire_lang(item.language)}  "
                f"{_wire_kind(item.kind)}  {item.detail}  -> {item.replacement}"
            )
        return 0

    py_counts = Counter(
        item.path for item in findings if item.language is Language.PYTHON
    )
    rust_indirect_counts = Counter(
        item.path for item in findings if item.kind is FindingKind.RUST_INDIRECT_LAUNCH
    )
    rust_git_counts = Counter(
        item.path for item in findings if item.kind is FindingKind.RUST_RAW_GIT
    )

    failures = _collect_failures(
        findings, py_counts, rust_indirect_counts, rust_git_counts
    )
    if failures:
        print("indirect-launch & ToolManifest guard failed:", file=sys.stderr)
        for block in failures:
            print(block, file=sys.stderr)
        return 1

    print(
        "indirect-launch & ToolManifest guard passed: "
        f"py-indirect={sum(py_counts.values())} "
        f"rust-indirect={sum(rust_indirect_counts.values())} "
        f"rust-raw-git={sum(rust_git_counts.values())} "
        "tool-manifest-violations=0"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
