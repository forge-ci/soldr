#!/usr/bin/env python3
"""Raw external-tool AST classification helpers for `async_tool_boundary_guard.py`
(soldr#5659, soldr#5717, soldr#5727).
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import ast
from dataclasses import dataclass
from enum import Enum
from pathlib import PurePosixPath


class RawToolKind(Enum):
    """Banned raw external CLI executable."""

    GIT = "git"
    GH = "gh"
    DOCKER = "docker"
    ARCHIVE = "archive"
    BINUTILS = "binutils"
    HOST_OPS = "host-ops"
    SOLDR = "soldr"
    UV = "uv"
    PROOFT = "prooft"
    AZ = "az"
    JSIGN = "jsign"
    MATURIN = "maturin"


CI_SCRIPTS_PREFIXES: tuple[str, ...] = ("ci/", ".github/scripts/")
CI_ONLY_TOOLS: frozenset[RawToolKind] = frozenset(
    {
        RawToolKind.SOLDR,
        RawToolKind.UV,
        RawToolKind.PROOFT,
        RawToolKind.AZ,
        RawToolKind.JSIGN,
        RawToolKind.MATURIN,
    }
)

_GIT_BINARIES: frozenset[str] = frozenset({"git", "git.exe"})
_GH_BINARIES: frozenset[str] = frozenset({"gh", "gh.exe"})
_DOCKER_BINARIES: frozenset[str] = frozenset(
    {"docker", "docker.exe", "dockercli.exe", "podman", "podman.exe"}
)
_ARCHIVE_BINARIES: frozenset[str] = frozenset(
    {"tar", "tar.exe", "zstd", "zstd.exe", "unzstd", "unzstd.exe"}
)
_BINUTILS_BINARIES: frozenset[str] = frozenset(
    {
        "readelf",
        "readelf.exe",
        "llvm-readelf",
        "llvm-readelf.exe",
        "ldd",
        "otool",
        "file",
        "file.exe",
        "objcopy",
        "objcopy.exe",
        "llvm-objcopy",
        "llvm-objcopy.exe",
        "rust-objcopy",
        "rust-objcopy.exe",
        "strip",
        "strip.exe",
        "llvm-strip",
        "llvm-strip.exe",
    }
)
_BINUTILS_SUFFIXES: tuple[str, ...] = ("-readelf", "-objcopy", "-strip")
_HOST_OPS_BINARIES: frozenset[str] = frozenset({"du", "du.exe", "sudo"})
_SOLDR_BINARIES: frozenset[str] = frozenset({"soldr", "soldr.exe"})
_UV_BINARIES: frozenset[str] = frozenset({"uv", "uv.exe", "uvx", "uvx.exe"})
_PROOFT_BINARIES: frozenset[str] = frozenset({"prooft", "prooft.exe"})
_AZ_BINARIES: frozenset[str] = frozenset({"az", "az.exe", "az.cmd"})
_MATURIN_BINARIES: frozenset[str] = frozenset({"maturin", "maturin.exe"})
_JAVA_BINARIES: frozenset[str] = frozenset({"java", "java.exe"})
_SOLDR_VAR_NAMES: frozenset[str] = frozenset(
    {
        "soldr",
        "soldr_bin",
        "soldr_exe",
        "driver",
        "actual_driver",
        "driver_raw",
        "_PREPARE_SOLDR_BIN",
    }
)
_MATURIN_VAR_NAMES: frozenset[str] = frozenset({"maturin", "maturin_bin"})
_DOCKER_CLI_SWITCH_FLAGS: frozenset[str] = frozenset(
    {"-switchlinuxengine", "-switchwindowsengine", "-switchdaemon"}
)
_SOLDR_SUBCOMMAND_PAIRS: dict[str, frozenset[str]] = {
    "toolchain": frozenset({"link", "doctor"}),
    "daemon": frozenset({"start", "stop", "status"}),
    "broker": frozenset({"stop", "remove"}),
    "gc": frozenset({"maintain"}),
    "logs": frozenset({"paths"}),
    "dylint": frozenset({"prepare", "--manifest-path"}),
    "cache": frozenset({"flush", "shutdown", "report"}),
    "lint": frozenset({"attest-plan"}),
    "zccache": frozenset({"--version"}),
    "--no-cache": frozenset({"build", "cargo", "rustc"}),
}


@dataclass(frozen=True)
class LocalArgvBinding:
    name: str
    tool: RawToolKind


@dataclass(frozen=True)
class ScopeBindings:
    argv: tuple[LocalArgvBinding, ...]
    program: tuple[LocalArgvBinding, ...]
    exec_callees: frozenset[str] = frozenset()


def dotted_name(node: ast.expr) -> str | None:
    if isinstance(node, ast.Name):
        return node.id
    if isinstance(node, ast.Attribute):
        parent = dotted_name(node.value)
        return f"{parent}.{node.attr}" if parent else node.attr
    return None


def basename_lower(program: str) -> str:
    return PurePosixPath(program.replace("\\", "/")).name.lower()


def lookup_binding(
    bindings: tuple[LocalArgvBinding, ...], name: str
) -> RawToolKind | None:
    for item in reversed(bindings):
        if item.name == name:
            return item.tool
    return None


def classify_program_literal(node: ast.expr) -> RawToolKind | None:
    if not (isinstance(node, ast.Constant) and isinstance(node.value, str)):
        return None
    base = basename_lower(node.value)
    if base in _GIT_BINARIES:
        return RawToolKind.GIT
    if base in _GH_BINARIES:
        return RawToolKind.GH
    if base in _DOCKER_BINARIES:
        return RawToolKind.DOCKER
    if base in _ARCHIVE_BINARIES:
        return RawToolKind.ARCHIVE
    base_no_exe = base[:-4] if base.endswith(".exe") else base
    if base in _BINUTILS_BINARIES or any(
        base_no_exe.endswith(suffix) for suffix in _BINUTILS_SUFFIXES
    ):
        return RawToolKind.BINUTILS
    if base in _HOST_OPS_BINARIES:
        return RawToolKind.HOST_OPS
    return _classify_build_tool(base)


def _classify_build_tool(base: str) -> RawToolKind | None:
    if base in _SOLDR_BINARIES:
        return RawToolKind.SOLDR
    if base in _UV_BINARIES:
        return RawToolKind.UV
    if base in _PROOFT_BINARIES:
        return RawToolKind.PROOFT
    if base in _AZ_BINARIES:
        return RawToolKind.AZ
    if base in _MATURIN_BINARIES:
        return RawToolKind.MATURIN
    return None


_STR_CAST_NAMES: frozenset[str] = frozenset({"str"})
_RESOLVE_ATTR_NAMES: frozenset[str] = frozenset({"resolve"})
_SEQ_CAST_NAMES: frozenset[str] = frozenset({"list", "tuple"})
_JSIGN_JAR_FLAGS: frozenset[str] = frozenset({"-jar"})
_JSIGN_STORETYPE_MARKERS: frozenset[str] = frozenset({"trustedsigning"})
_JSIGN_SUBSTR = "jsign"
_CARGO_SUBCMDS: frozenset[str] = frozenset({"cargo"})
_SOLDR_UNCONDITIONAL_SUBCMDS: frozenset[str] = frozenset(
    {"cargo", "rustup", "session-end"}
)
_SOLDR_TARGET_SUBCMDS: frozenset[str] = frozenset({"prepare", "env"})
_SOLDR_ARCHIVE_SUBCMDS: frozenset[str] = frozenset({"archive"})
_SOLDR_ARCHIVE_FLAGS: frozenset[str] = frozenset({"--input", "--stage-dir"})
_SOLDR_WHEEL_SUBCMDS: frozenset[str] = frozenset({"wheel"})
_SOLDR_JSON_SUBCMDS: frozenset[str] = frozenset({"shims", "version"})
_TARGET_FLAGS: frozenset[str] = frozenset({"--target"})
_RELEASE_FLAGS: frozenset[str] = frozenset({"--release"})
_JSON_FLAGS: frozenset[str] = frozenset({"--json"})


def unwrap_program_var(node: ast.expr) -> str | None:
    if isinstance(node, ast.Name):
        return node.id
    if (
        isinstance(node, ast.Call)
        and isinstance(node.func, ast.Name)
        and node.func.id in _STR_CAST_NAMES
        and len(node.args) == 1
    ):
        arg = node.args[0]
        if isinstance(arg, ast.Name):
            return arg.id
        if (
            isinstance(arg, ast.Call)
            and isinstance(arg.func, ast.Attribute)
            and arg.func.attr in _RESOLVE_ATTR_NAMES
            and isinstance(arg.func.value, ast.Name)
        ):
            return arg.func.value.id
    return None


_PROGRAM_WRAPPERS = frozenset({"str", "Path", "pathlib.Path", "shutil.which", "which"})


def _possible_programs(node: ast.expr) -> tuple[ast.expr, ...]:
    if (
        isinstance(node, ast.Call)
        and dotted_name(node.func) in _PROGRAM_WRAPPERS
        and node.args
    ):
        return (node.args[0],)
    if isinstance(node, ast.BinOp) and isinstance(node.op, ast.Div):
        return (node.right,)
    if isinstance(node, ast.BoolOp):
        return tuple(node.values)
    if isinstance(node, ast.IfExp):
        return node.body, node.orelse
    return ()


def classify_program_expr(
    node: ast.expr, program_bindings: tuple[LocalArgvBinding, ...]
) -> RawToolKind | None:
    literal = classify_program_literal(node)
    if literal is not None:
        return literal
    for candidate in _possible_programs(node):
        if hit := classify_program_expr(candidate, program_bindings):
            return hit
    var_name = unwrap_program_var(node)
    if var_name is not None:
        bound = lookup_binding(program_bindings, var_name)
        if bound is not None:
            return bound
        if var_name in _SOLDR_VAR_NAMES:
            return RawToolKind.SOLDR
        if var_name in _MATURIN_VAR_NAMES:
            return RawToolKind.MATURIN
    return None


def str_literals(nodes: list[ast.expr]) -> list[str]:
    return [
        elt.value
        for elt in nodes
        if isinstance(elt, ast.Constant) and isinstance(elt.value, str)
    ]


def has_docker_cli_switch_flag(nodes: list[ast.expr]) -> bool:
    return any(tok.lower() in _DOCKER_CLI_SWITCH_FLAGS for tok in str_literals(nodes))


def is_jsign_argv(first: ast.expr, rest: list[ast.expr]) -> bool:
    if not (isinstance(first, ast.Constant) and isinstance(first.value, str)):
        return False
    if basename_lower(first.value) not in _JAVA_BINARIES:
        return False
    lits = [tok.lower() for tok in str_literals(rest)]
    lits_set = set(lits)
    return bool(lits_set & _JSIGN_JAR_FLAGS) and (
        bool(lits_set & _JSIGN_STORETYPE_MARKERS)
        or any(_JSIGN_SUBSTR in t for t in lits)
    )


def has_soldr_subcommand_signature(rest: list[ast.expr]) -> bool:
    if not rest:
        return False
    lits = str_literals(rest)
    if not lits:
        return False
    first_tok = (
        rest[0].value
        if isinstance(rest[0], ast.Constant) and isinstance(rest[0].value, str)
        else None
    )
    if first_tok is None:
        # e.g. [binary, *(... "--no-cache"), "cargo", ...]
        return isinstance(rest[0], ast.Starred) and bool(set(lits) & _CARGO_SUBCMDS)
    tail_lits = set(str_literals(rest[1:]))
    if first_tok in _SOLDR_UNCONDITIONAL_SUBCMDS:
        return True
    if first_tok in _SOLDR_TARGET_SUBCMDS and bool(tail_lits & _TARGET_FLAGS):
        return True
    if first_tok in _SOLDR_ARCHIVE_SUBCMDS and bool(tail_lits & _SOLDR_ARCHIVE_FLAGS):
        return True
    if first_tok in _SOLDR_WHEEL_SUBCMDS and bool(tail_lits & _RELEASE_FLAGS):
        return True
    if first_tok in _SOLDR_JSON_SUBCMDS and bool(tail_lits & _JSON_FLAGS):
        return True
    second = (
        rest[1].value
        if len(rest) >= 2
        and isinstance(rest[1], ast.Constant)
        and isinstance(rest[1].value, str)
        else None
    )
    return second is not None and second in _SOLDR_SUBCOMMAND_PAIRS.get(
        first_tok, frozenset()
    )


def classify_argv_expr(
    node: ast.expr, program_bindings: tuple[LocalArgvBinding, ...] = ()
) -> RawToolKind | None:
    if isinstance(node, (ast.List, ast.Tuple)) and node.elts:
        if is_jsign_argv(node.elts[0], node.elts[1:]):
            return RawToolKind.JSIGN
        hit = classify_program_expr(node.elts[0], program_bindings)
        if hit is not None:
            return hit
        if has_docker_cli_switch_flag(node.elts[1:]):
            return RawToolKind.DOCKER
        if has_soldr_subcommand_signature(node.elts[1:]):
            return RawToolKind.SOLDR
    return None


def iter_scope_nodes(scope: ast.AST) -> list[ast.AST]:
    """Walk all AST nodes in ``scope`` without descending into nested defs."""
    result: list[ast.AST] = []
    stack: list[ast.AST] = list(ast.iter_child_nodes(scope))
    while stack:
        current = stack.pop()
        if isinstance(current, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
            continue
        result.append(current)
        stack.extend(ast.iter_child_nodes(current))
    return result


def unwrap_sequence_cast(node: ast.expr) -> ast.expr:
    """Unwrap ``list(x)`` / ``tuple(x)`` around an argv variable."""
    if (
        isinstance(node, ast.Call)
        and isinstance(node.func, ast.Name)
        and node.func.id in _SEQ_CAST_NAMES
        and len(node.args) == 1
        and not node.keywords
    ):
        return node.args[0]
    return node
