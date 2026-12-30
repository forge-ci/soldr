"""Source-level launch sites for the soldr#5521 guard and inventory.

Resolve direct constructors and file-local forwarding helpers, without treating
unrelated argv literals, log examples or every function named 'run' as launches.
"""

# pyright: strict
from __future__ import annotations

import ast
import re
import shlex
from collections.abc import Iterator
from dataclasses import dataclass


@dataclass(frozen=True)
class Launch:
    line: int
    executable: str | None
    expression: str
    operation: str


_PY_SINKS = frozenset(
    {
        "subprocess.run",
        "subprocess.call",
        "subprocess.check_call",
        "subprocess.check_output",
        "subprocess.Popen",
        "asyncio.create_subprocess_exec",
        "run_captured",
        "_run_captured_process",
        "checked_output",
        "run_command",
        "execute_async",
        "run_cmd",
    }
)


def _name(node: ast.expr, aliases: dict[str, str]) -> str:
    if isinstance(node, ast.Name):
        return aliases.get(node.id, node.id)
    if isinstance(node, ast.Attribute):
        return _name(node.value, aliases) + "." + node.attr
    return ""


def parse_executable_expr(node: ast.expr, env: dict[str, ast.expr]) -> ast.expr:
    seen: set[str] = set()
    while True:
        if isinstance(node, ast.Name) and node.id in env and node.id not in seen:
            seen.add(node.id)
            node = env[node.id]
        elif isinstance(node, ast.Starred):
            node = node.value
        elif (
            isinstance(node, ast.Call)
            and len(node.args) == 1
            and _name(node.func, {})
            in {
                "str",
                "list",
                "tuple",
                "Path",
                "pathlib.Path",
                "os.fspath",
                "shutil.which",
            }
        ):
            node = node.args[0]
        else:
            return node


def parse_launch_argv(call: ast.Call, position: int) -> ast.expr | None:
    if len(call.args) > position:
        return call.args[position]
    return next(
        (
            kw.value
            for kw in call.keywords
            if kw.arg in {"args", "argv", "cmd", "command", "program", "executable"}
        ),
        None,
    )


def _local_nodes(scope: ast.AST) -> Iterator[ast.AST]:
    for child in ast.iter_child_nodes(scope):
        if not isinstance(
            child, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef, ast.Lambda)
        ):
            yield child
            yield from _local_nodes(child)


def parse_import_aliases(tree: ast.AST, aliases: dict[str, str]) -> None:
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            for item in node.names:
                aliases[item.asname or item.name] = item.name
        elif isinstance(node, ast.ImportFrom):
            for item in node.names:
                aliases[item.asname or item.name] = (
                    f"{node.module}."
                    if node.module in {"subprocess", "asyncio"}
                    else ""
                ) + item.name


def _register_forwarders(
    tree: ast.AST, aliases: dict[str, str], sinks: dict[str, int]
) -> None:
    for fn in ast.walk(tree):
        if not isinstance(fn, (ast.FunctionDef, ast.AsyncFunctionDef)):
            continue
        params = [arg.arg for arg in (*fn.args.posonlyargs, *fn.args.args)]
        for call in _local_nodes(fn):
            if not isinstance(call, ast.Call):
                continue
            index = sinks.get(_name(call.func, aliases))
            if index is None:
                continue
            arg = parse_launch_argv(call, index)
            if isinstance(arg, (ast.List, ast.Tuple)) and arg.elts:
                arg = arg.elts[0]
            if isinstance(arg, ast.Name) and arg.id in params:
                sinks[fn.name] = params.index(arg.id)


def python_launches(tree: ast.Module) -> Iterator[Launch]:
    aliases: dict[str, str] = {}
    parse_import_aliases(tree, aliases)
    sinks = dict.fromkeys(_PY_SINKS, 0)
    sinks["run_streaming"] = 1
    _register_forwarders(tree, aliases, sinks)
    for scope in ast.walk(tree):
        if not isinstance(scope, (ast.Module, ast.FunctionDef, ast.AsyncFunctionDef)):
            continue
        env: dict[str, ast.expr] = {}
        if isinstance(scope, (ast.FunctionDef, ast.AsyncFunctionDef)):
            params = [*scope.args.posonlyargs, *scope.args.args]
            for param, default in zip(
                reversed(params), reversed(scope.args.defaults), strict=False
            ):
                env[param.arg] = default
        for node in _local_nodes(scope):
            if (
                isinstance(node, ast.Assign)
                and len(node.targets) == 1
                and isinstance(node.targets[0], ast.Name)
            ):
                env[node.targets[0].id] = parse_executable_expr(node.value, env)
            if (
                isinstance(node, ast.AnnAssign)
                and isinstance(node.target, ast.Name)
                and node.value
            ):
                env[node.target.id] = parse_executable_expr(node.value, env)
            if not isinstance(node, ast.Call):
                continue
            yield from _call_sites(node, env, aliases, sinks)


_GENERIC_HELPERS = frozenset({"run", "_run"})


def _call_sites(
    node: ast.Call,
    env: dict[str, ast.expr],
    aliases: dict[str, str],
    sinks: dict[str, int],
) -> Iterator[Launch]:
    name = _name(parse_executable_expr(node.func, env), aliases)
    index = sinks.get(name)
    if index is None:
        if (
            name not in _GENERIC_HELPERS
            or not node.args
            or not isinstance(
                parse_executable_expr(node.args[0], env), (ast.List, ast.Tuple)
            )
        ):
            return
        index = 0
    arg = parse_launch_argv(node, index)
    if arg is None:
        return
    value = parse_executable_expr(arg, env)
    op = name
    if isinstance(value, (ast.List, ast.Tuple)) and value.elts:
        if len(value.elts) > 1 and isinstance(value.elts[1], ast.Constant):
            op = str(value.elts[1].value)
        value = parse_executable_expr(value.elts[0], env)
    program = (
        value.value
        if isinstance(value, ast.Constant) and isinstance(value.value, str)
        else None
    )
    yield Launch(node.lineno, program, ast.unparse(value), op)


_RUST_ALIAS = re.compile(r"\b(?:Command|ManagedCommand|CommandSpec)\s+as\s+(\w+)")
_FN = re.compile(r"\bfn\s+(\w+)\s*\(([^)]*)\)")
_LET = re.compile(r"\b(?:let(?:\s+mut)?|const|static)\s+(\w+)(?:\s*:[^=;]+)?\s*=\s*")
_LITERAL = re.compile(
    r'(?:r(?P<hash>\#*)"(.*?)"(?P=hash)|"((?:[^"\\]|\\.)*)")', re.DOTALL
)
_WRAP = re.compile(r"(?:[\w:]+::(?:new|from)|[\w.]+\.join)\s*\(\s*")
_IDENT = re.compile(r"[A-Za-z_]\w*")


@dataclass(frozen=True)
class _RustArgument:
    executable: str | None
    expression: str


@dataclass(frozen=True, order=True)
class _CallOffset:
    start: int
    end: int


def _rust_arg(text: str, env: dict[str, str]) -> _RustArgument:
    text = text.lstrip()
    while trivia := re.match(
        r"(?:/\*.*?\*/|//[^\n]*\n|&(?:mut\s+)?)\s*", text, re.DOTALL
    ):
        text = text[trivia.end() :]
    while wrapper := _WRAP.match(text):
        text = text[wrapper.end() :]
    if literal := _LITERAL.match(text):
        return _RustArgument(literal[2] or literal[3], literal[0])
    if ident := _IDENT.match(text):
        return _RustArgument(env.get(ident[0]), ident[0])
    return _RustArgument(None, text.split(")", 1)[0][:100])


def _rust_sites(
    source: str, masked: str, pattern: re.Pattern[str]
) -> list[_CallOffset]:
    # Parameter forwarded to a process constructor in a file-local helper.
    helpers: dict[str, int] = {}
    funcs = list(_FN.finditer(masked))
    starts = [fn.start() for fn in funcs] + [len(source)]
    for i, fn in enumerate(funcs):
        params = [p.split(":", 1)[0].strip() for p in fn[2].split(",")]
        for ctor in pattern.finditer(masked, fn.end(), starts[i + 1]):
            expr = _rust_arg(source[ctor.end() : ctor.end() + 512], {}).expression
            if expr in params:
                helpers[fn[1]] = params.index(expr)
    sites = [_CallOffset(m.start(), m.end()) for m in pattern.finditer(masked)]
    for name, pos in helpers.items():
        for m in re.finditer(r"\b" + re.escape(name) + r"\s*\(", masked):
            if masked[: m.start()].rstrip().endswith(("fn", ".")):
                continue
            end = m.end()
            for _ in range(pos):
                end = masked.find(",", end) + 1
            if end:
                sites.append(_CallOffset(m.start(), end))
    return sorted(sites)


def rust_launches(source: str, masked: str) -> Iterator[Launch]:
    """Command literals in source, call sites only in comment/string-masked code."""
    names = ["Command", "ManagedCommand", "CommandSpec", *_RUST_ALIAS.findall(masked)]
    pattern = re.compile(r"\b(?:" + "|".join(names) + r")\s*::\s*new\s*\(")
    sites = _rust_sites(source, masked, pattern)
    env: dict[str, str] = {}
    start = 0
    for site in sites:
        offset = site.start
        end = site.end
        # Do not mistake a parameter in another function for a previous let binding.
        for fn in _FN.finditer(masked, start, offset):
            env.clear()
            start = fn.end()
        for binding in _LET.finditer(masked, start, offset):
            val = _rust_arg(source[binding.end() : binding.end() + 512], env).executable
            if val is not None:
                env[binding[1]] = val
            else:
                env.pop(binding[1], None)
        start = offset
        argument = _rust_arg(source[end : end + 512], env)
        op = re.search(
            r'\.args?\(\s*\[?\s*"([^"]+)"', source[end : end + 400].split(";", 1)[0]
        )
        yield Launch(
            source.count("\n", 0, offset) + 1,
            argument.executable,
            argument.expression,
            op[1] if op else "launch",
        )


def _without_heredocs(lines: list[str]) -> Iterator[str]:
    delimiter: str | None = None
    for line in lines:
        if delimiter is not None:
            if line.strip() == delimiter:
                delimiter = None
            yield ""
            continue
        if marker := re.search(r"""(?<!<)<<-?\s*['"]?(\w+)['"]?\s*$""", line):
            delimiter = marker[1]
        yield line


def _workflow_block_end(lines: list[str], idx: int, indent: int) -> int:
    while idx < len(lines) and (
        not lines[idx].strip() or len(lines[idx]) - len(lines[idx].lstrip()) > indent
    ):
        idx += 1
    return idx


def shell_launches(source: str, *, workflow: bool) -> Iterator[Launch]:
    """Read logical shell lines and folded or literal workflow run blocks."""
    lines = source.splitlines()
    if not workflow:
        lines = list(_without_heredocs(lines))
    idx = 0
    while idx < len(lines):
        line = lines[idx]
        idx += 1
        number = idx
        if workflow:
            match = re.match(r"^(\s*)(?:-\s+)?run:\s*(.*)$", line)
            if not match:
                continue
            line = match[2]
            if line.startswith((">", "|")):
                end = _workflow_block_end(lines, idx, len(match[1]))
                block = [part.strip() for part in lines[idx:end]]
                idx = end
                if line.startswith("|"):
                    for site in shell_launches("\n".join(block), workflow=False):
                        yield Launch(
                            number + site.line,
                            site.executable,
                            site.expression,
                            site.operation,
                        )
                    continue
                line = " ".join(block)
            elif len(line) > 1 and line[0] == line[-1] and line[0] in {"'", '"'}:
                line = line[1:-1]
        while line.endswith("\\") and idx < len(lines):
            line = line[:-1] + lines[idx].strip()
            idx += 1
        yield from parse_shell_command(number, line)


def parse_shell_command(number: int, line: str) -> Iterator[Launch]:
    try:
        argv = shlex.split(line, comments=True)
    except ValueError:
        return
    while argv and (
        "=" in argv[0] or argv[0] in {"exec", "command", "sudo", "env", "then", "if"}
    ):
        argv.pop(0)
    if not argv or not re.fullmatch(
        r"(?:[a-zA-Z_./][a-zA-Z0-9_.+/-]*|\$\{?\w+\}?)", argv[0]
    ):
        return
    if argv[0] not in {
        "elif",
        "until",
        "not",
        "test",
        ".",
        "case",
        "esac",
        "unset",
        "continue",
        "source",
        "trap",
        "import",
        "assert",
        "raise",
        "export",
        "break",
        "in",
        "while",
        "read",
        "function",
        "def",
        "from",
        "with",
        "try",
        "pass",
        "except",
        "throw",
        "echo",
        "printf",
        "set",
        "fi",
        "do",
        "done",
        "cd",
        "exit",
        "return",
        "local",
        "for",
        "else",
        "}",
        "{",
    }:
        yield Launch(
            number,
            None if "$" in argv[0] else argv[0],
            argv[0],
            argv[1] if len(argv) > 1 else "launch",
        )
