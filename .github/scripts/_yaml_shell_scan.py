"""Stdlib YAML ``run:`` block and shell command scanner (soldr#5521, soldr#5719).

Shared between ``workflow_shell_tool_guard.py`` and ``command_inventory.py``.
Parses workflow/action YAML structurally (inline, literal ``|``, folded ``>``/``>-``)
while distinguishing host step ``run:`` blocks from action ``with: run:`` inputs,
and scans shell statements for raw and variable-indirected tool invocations.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import re
import shlex
from collections.abc import Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import PurePosixPath

_BLOCK_SCALAR_RE = re.compile(r"^([|>])([-+])?\d*\s*(?:#.*)?$")
_VAR_ASSIGN_RE = re.compile(
    r"^(?:export\s+|local\s+|readonly\s+)?([A-Za-z_][A-Za-z0-9_]*)=(.*)$"
)
_DEFAULT_VAR_RE = re.compile(r"^\$\{[A-Za-z_][A-Za-z0-9_]*:-([^}]+)\}$")
_VAR_ONLY_RE = re.compile(
    r'^(?:"?\$([A-Za-z_][A-Za-z0-9_]*)"?|"?\$\{([A-Za-z_][A-Za-z0-9_]*)\}"?)$'
)
_HEREDOC_RE = re.compile(r"<<-?\s*['\"]?([A-Za-z_][A-Za-z0-9_-]*)['\"]?")
_ENV_PREFIX_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*=")
_BACKTICK_RE = re.compile(r"`([^`\n]+)`")

_PYTHON_BINS: frozenset[str] = frozenset(
    {"python", "python3", "python.exe", "python3.exe", "py"}
)
_SHELL_BINS: frozenset[str] = frozenset(
    {"sh", "bash", "dash", "zsh", "ash", "ksh", "cmd", "cmd.exe"}
)
_CURL_WGET_BINS: frozenset[str] = frozenset({"curl", "curl.exe", "wget", "wget.exe"})
_GH_BINS: frozenset[str] = frozenset({"gh", "gh.exe"})
_GIT_BINS: frozenset[str] = frozenset({"git", "git.exe"})
_EVAL_BINS: frozenset[str] = frozenset({"eval"})
_ENV_WRAPPER_BINS: frozenset[str] = frozenset({"env"})
_SUDO_WRAPPER_BINS: frozenset[str] = frozenset({"sudo"})
_TIMEOUT_WRAPPER_BINS: frozenset[str] = frozenset({"timeout"})
_DECL_PREFIXES: frozenset[str] = frozenset({"export", "local", "readonly"})
_YAML_USES_KEYS: frozenset[str] = frozenset({"uses"})
_YAML_WITH_KEYS: frozenset[str] = frozenset({"with"})
_YAML_RUN_KEYS: frozenset[str] = frozenset({"run"})
_DASH_C_EXACT: frozenset[str] = frozenset({"-c"})
_SHORT_C_CHAR = "c"

_CONTROL_PREFIXES: frozenset[str] = frozenset(
    {
        "if",
        "elif",
        "then",
        "else",
        "do",
        "while",
        "until",
        "!",
        "time",
        "command",
        "exec",
        "nohup",
        "builtin",
        "{",
        "(",
    }
)
_INERT_PRINT_BINS: frozenset[str] = frozenset(
    {"echo", "printf", "Write-Host", "Write-Output", "throw"}
)
_SHELL_SEPARATORS: frozenset[str] = frozenset({";", "&&", "||", "|", "|&", "&"})
_DASH_C_FLAGS: frozenset[str] = frozenset({"-c", "-lc", "-ec", "-euo"})
_ALLOWED_PASSTHROUGH_VARS: frozenset[str] = frozenset({"@", "*"})


class YamlRunSurface(Enum):
    """Distinguishes host step ``run:`` blocks from action ``with: run:`` inputs."""

    STEP_RUN = "step-run"
    WITH_RUN = "with-run"


class ToolFamily(Enum):
    """Canonical external tool / indirect-launch family detected in shell/YAML."""

    GIT = "git"
    GH = "gh"
    CURL = "curl"
    WGET = "wget"
    PYTHON_C = "python-c"
    SHELL_C = "shell-c"
    EVAL = "eval"
    DYNAMIC_UNRESOLVED = "dynamic-unresolved"


# stringly: edge
def tool_family_wire(family: ToolFamily) -> str:
    return family.value


# stringly: edge
def surface_wire(surface: YamlRunSurface) -> str:
    return surface.value


@dataclass(frozen=True)
class NumberedLine:
    """One 1-based source line and its text."""

    lineno: int
    text: str


@dataclass(frozen=True)
class CmdSubstExtraction:
    """Extracted ``$(...)`` command-substitution bodies plus stripped outer line."""

    bodies: tuple[str, ...]
    outer: str


@dataclass(frozen=True)
class YamlScalarRead:
    """Result of reading one YAML block scalar."""

    lines: tuple[NumberedLine, ...]
    next_idx: int


@dataclass(frozen=True)
class YamlRunBlock:
    """One extracted ``run:`` scalar from a workflow or composite action YAML."""

    surface: YamlRunSurface
    start_line: int
    folded: bool
    lines: tuple[NumberedLine, ...]
    action_ref: str | None = None


@dataclass(frozen=True)
class _ParsedYamlRun:
    block: YamlRunBlock
    next_idx: int


@dataclass(frozen=True)
class ClassifiedProgram:
    """Matched external tool family and formatted operation label."""

    family: ToolFamily
    operation: str


@dataclass(frozen=True)
class HitDedupKey:
    """Deduplication key for shell/YAML hits within a file."""

    line: int
    family: ToolFamily
    operation: str


@dataclass(frozen=True)
class ShellHit:
    """One raw or indirect command invocation discovered inside a shell/YAML block."""

    path: str
    line: int
    family: ToolFamily
    operation: str
    indirect: bool
    surface: YamlRunSurface | None
    var_name: str | None = None


def _find_matching_paren(line: str, start: int) -> int | None:
    depth = 1
    pos = start
    sub_quote: str | None = None
    escaped = False
    while pos < len(line) and depth > 0:
        c = line[pos]
        if escaped:
            escaped = False
        elif c == "\\" and sub_quote != "'":
            escaped = True
        elif sub_quote is not None:
            if c == sub_quote:
                sub_quote = None
        elif c in ("'", '"'):
            sub_quote = c
        elif c == "(":
            depth += 1
        elif c == ")":
            depth -= 1
        pos += 1
    return pos if depth == 0 else None


def _extract_cmd_substs(line: str) -> CmdSubstExtraction:
    """Extract top-level ``$(...)`` bodies and return stripped outer line."""
    bodies: list[str] = []
    out: list[str] = []
    idx = 0
    length = len(line)
    in_single = False
    while idx < length:
        ch = line[idx]
        if ch == "'" and (idx == 0 or line[idx - 1] != "\\"):
            in_single = not in_single
            out.append(ch)
            idx += 1
            continue
        if not in_single and ch == "$" and idx + 1 < length and line[idx + 1] == "(":
            if idx + 2 < length and line[idx + 2] == "(":
                out.append("$(")
                idx += 2
                continue
            end_pos = _find_matching_paren(line, idx + 2)
            if end_pos is not None:
                bodies.append(line[idx + 2 : end_pos - 1])
                out.append("__SUB__")
                idx = end_pos
                continue
        out.append(ch)
        idx += 1
    return CmdSubstExtraction(bodies=tuple(bodies), outer="".join(out))


def _indent_of(line: str) -> int:
    return len(line) - len(line.lstrip(" "))


def _strip_quotes(raw: str) -> str:
    text = raw.strip()
    if len(text) >= 2 and text[0] == text[-1] and text[0] in ("'", '"'):
        return text[1:-1]
    return text


def _read_yaml_block_scalar(
    lines: Sequence[str],
    start_idx: int,
    key_indent: int,
    folded: bool,
) -> YamlScalarRead:
    collected: list[NumberedLine] = []
    block_indent: int | None = None
    idx = start_idx
    while idx < len(lines):
        raw = lines[idx]
        if not raw.strip():
            collected.append(NumberedLine(idx + 1, ""))
            idx += 1
            continue
        indent = _indent_of(raw)
        if indent <= key_indent:
            break
        if block_indent is None:
            block_indent = indent
        stripped = raw[block_indent:] if len(raw) >= block_indent else raw.lstrip(" ")
        collected.append(NumberedLine(idx + 1, stripped))
        idx += 1
    while collected and not collected[-1].text.strip():
        collected.pop()
    if folded and collected:
        first_line = collected[0].lineno
        joined = " ".join(item.text.strip() for item in collected if item.text.strip())
        return YamlScalarRead(lines=(NumberedLine(first_line, joined),), next_idx=idx)
    return YamlScalarRead(lines=tuple(collected), next_idx=idx)


@dataclass
class _YamlScanState:
    in_with_indent: int | None = None
    current_step_indent: int | None = None
    current_uses: str | None = None


def _parse_yaml_run_value(
    lines: Sequence[str],
    idx: int,
    key_indent: int,
    val: str,
    state: _YamlScanState,
) -> _ParsedYamlRun:
    surface = (
        YamlRunSurface.WITH_RUN
        if state.in_with_indent is not None
        else YamlRunSurface.STEP_RUN
    )
    action_ref = state.current_uses if surface is YamlRunSurface.WITH_RUN else None
    block_match = _BLOCK_SCALAR_RE.match(val)
    if block_match is not None:
        folded = block_match.group(1) == ">"
        scalar = _read_yaml_block_scalar(lines, idx + 1, key_indent, folded=folded)
        return _ParsedYamlRun(
            block=YamlRunBlock(
                surface=surface,
                start_line=idx + 1,
                folded=folded,
                lines=scalar.lines,
                action_ref=action_ref,
            ),
            next_idx=scalar.next_idx,
        )
    return _ParsedYamlRun(
        block=YamlRunBlock(
            surface=surface,
            start_line=idx + 1,
            folded=False,
            lines=(NumberedLine(idx + 1, _strip_quotes(val)),),
            action_ref=action_ref,
        ),
        next_idx=idx + 1,
    )


def extract_yaml_run_blocks(text: str) -> tuple[YamlRunBlock, ...]:
    """Parse workflow/action YAML and extract step ``run:`` vs ``with: run:`` blocks."""
    lines = text.splitlines()
    blocks: list[YamlRunBlock] = []
    state = _YamlScanState()
    idx = 0

    while idx < len(lines):
        raw = lines[idx]
        stripped = raw.strip()
        if not stripped or stripped.startswith("#"):
            idx += 1
            continue
        indent = _indent_of(raw)
        if state.in_with_indent is not None and indent <= state.in_with_indent:
            state.in_with_indent = None

        if stripped.startswith("- ") or stripped == "-":
            state.current_step_indent = indent
            state.current_uses = None
            state.in_with_indent = None
            content, key_indent = stripped[1:].lstrip(" "), indent + 2
        else:
            if (
                state.current_step_indent is not None
                and indent < state.current_step_indent
            ):
                state.current_step_indent = None
                state.current_uses = None
                state.in_with_indent = None
            content, key_indent = stripped, indent

        key, sep, rest = content.partition(":")
        if not sep:
            idx += 1
            continue
        key_clean, val = key.strip(), rest.strip()
        if key_clean in _YAML_USES_KEYS and state.in_with_indent is None:
            state.current_uses = _strip_quotes(val.split("#", 1)[0].strip())
        elif key_clean in _YAML_WITH_KEYS and not val:
            state.in_with_indent = key_indent
        elif key_clean in _YAML_RUN_KEYS:
            parsed = _parse_yaml_run_value(lines, idx, key_indent, val, state)
            blocks.append(parsed.block)
            idx = parsed.next_idx
            continue
        idx += 1

    return tuple(blocks)


def _basename_lower(token: str) -> str:
    cleaned = _strip_quotes(token).replace("\\", "/")
    return PurePosixPath(cleaned).name.lower()


def _strip_shell_comment(line: str) -> str:
    quote: str | None = None
    escaped = False
    for idx, ch in enumerate(line):
        if escaped:
            escaped = False
            continue
        if ch == "\\" and quote != "'":
            escaped = True
            continue
        if quote is not None:
            if ch == quote:
                quote = None
            continue
        if ch in ("'", '"'):
            quote = ch
            continue
        if ch == "#" and (idx == 0 or line[idx - 1].isspace()):
            return line[:idx]
    return line


def _join_continuations(
    numbered_lines: Sequence[NumberedLine],
) -> list[NumberedLine]:
    joined: list[NumberedLine] = []
    acc_line: int | None = None
    acc_parts: list[str] = []
    heredoc_delim: str | None = None

    def _flush() -> None:
        nonlocal acc_line
        if acc_parts and acc_line is not None:
            joined.append(NumberedLine(acc_line, " ".join(acc_parts)))
            acc_line = None
            acc_parts.clear()

    for item in numbered_lines:
        if heredoc_delim is not None:
            if item.text.strip() == heredoc_delim:
                heredoc_delim = None
            continue
        stripped = _strip_shell_comment(item.text).rstrip()
        if not stripped.strip():
            _flush()
            continue
        hd_match = _HEREDOC_RE.search(stripped)
        if hd_match is not None:
            heredoc_delim = hd_match.group(1)
        if stripped.endswith("\\") and not stripped.endswith("\\\\"):
            acc_line = item.lineno if acc_line is None else acc_line
            acc_parts.append(stripped[:-1].strip())
            continue
        if acc_parts and acc_line is not None:
            acc_parts.append(stripped.strip())
            _flush()
        else:
            joined.append(NumberedLine(item.lineno, stripped))

    _flush()
    return joined


def _split_shell_commands(line: str) -> list[list[str]]:
    lexer = shlex.shlex(line, posix=True, punctuation_chars=";&|")
    lexer.whitespace_split = True
    try:
        tokens = list(lexer)
    except ValueError:
        tokens = line.split()
    commands: list[list[str]] = []
    current: list[str] = []
    for tok in tokens:
        if tok in _SHELL_SEPARATORS:
            if current:
                commands.append(current)
                current = []
        else:
            current.append(tok)
    if current:
        commands.append(current)
    return commands


def _resolve_var_rhs(rhs: str) -> str | None:
    cleaned = _strip_quotes(rhs.strip())
    if not cleaned:
        return None
    default_match = _DEFAULT_VAR_RE.fullmatch(cleaned)
    if default_match is not None:
        cleaned = _strip_quotes(default_match.group(1))
    if not cleaned:
        return None
    if "/" in cleaned or "\\" in cleaned:
        tail = cleaned.replace("\\", "/").rsplit("/", 1)[-1]
        if (
            tail
            and "$" not in tail
            and "{" not in tail
            and "}" not in tail
            and " " not in tail
        ):
            return tail
    if cleaned.startswith("$") or " " in cleaned or "(" in cleaned:
        return None
    return cleaned


def _record_var_assignment(line: str, var_map: dict[str, str | None]) -> bool:
    stripped = line.strip()
    match = _VAR_ASSIGN_RE.match(stripped)
    if match is None:
        return False
    name, rhs = match.group(1), match.group(2).strip()
    if rhs.find(" ") != -1 and not (
        (rhs.startswith('"') and rhs.endswith('"'))
        or (rhs.startswith("'") and rhs.endswith("'"))
        or rhs.startswith("$(")
        or rhs.startswith("${")
    ):
        return False
    if (rhs.startswith('"$(cygpath ') or rhs.startswith("$(cygpath ")) and var_map.get(
        name
    ) is not None:
        return True
    var_map[name] = _resolve_var_rhs(rhs)
    return True


def _skip_wrapper_flags(
    tokens: Sequence[str], idx: int, *, allow_env_assign: bool = False
) -> int:
    while idx < len(tokens) and (
        tokens[idx].startswith("-")
        or (allow_env_assign and _ENV_PREFIX_RE.match(tokens[idx]) is not None)
    ):
        idx += 1
    return idx


def _strip_command_wrappers(tokens: Sequence[str]) -> list[str]:
    idx = 0
    while idx < len(tokens):
        tok = tokens[idx]
        if tok in _CONTROL_PREFIXES or _ENV_PREFIX_RE.match(tok):
            idx += 1
        elif tok in _ENV_WRAPPER_BINS:
            idx = _skip_wrapper_flags(tokens, idx + 1, allow_env_assign=True)
        elif tok in _SUDO_WRAPPER_BINS:
            idx = _skip_wrapper_flags(tokens, idx + 1)
        elif tok in _TIMEOUT_WRAPPER_BINS:
            idx = _skip_wrapper_flags(tokens, idx + 1)
            if idx < len(tokens):
                idx += 1
        else:
            break
    return list(tokens[idx:])


def _has_dash_c_flag(args: Sequence[str], *, shell_flags: bool) -> bool:
    for arg in args[:4]:
        if arg in _DASH_C_EXACT:
            return True
        if shell_flags and arg in _DASH_C_FLAGS:
            return True
        if (
            arg.startswith("-")
            and not arg.startswith("--")
            and _SHORT_C_CHAR in arg[1:]
        ):
            return True
    return False


def _classify_program_and_args(
    program: str,
    rest: Sequence[str],
    *,
    indirect: bool,
    var_name: str | None = None,
) -> ClassifiedProgram | None:
    base = _basename_lower(program)
    if base in _EVAL_BINS:
        return ClassifiedProgram(ToolFamily.EVAL, "eval")
    if base in _PYTHON_BINS:
        if _has_dash_c_flag(rest, shell_flags=False):
            return ClassifiedProgram(ToolFamily.PYTHON_C, f"{base} -c")
        return None
    if base in _SHELL_BINS:
        if _has_dash_c_flag(rest, shell_flags=True):
            return ClassifiedProgram(ToolFamily.SHELL_C, f"{base} -c")
        return None
    if base in _CURL_WGET_BINS:
        family = ToolFamily.CURL if base.startswith("curl") else ToolFamily.WGET
        label = f"${var_name} -> {base}" if indirect and var_name else base
        return ClassifiedProgram(family, label)
    if base in _GH_BINS or base in _GIT_BINS:
        family = ToolFamily.GH if base in _GH_BINS else ToolFamily.GIT
        prefix = tool_family_wire(family)
        op = f"{prefix} {rest[0]}".strip() if rest else prefix
        label = f"${var_name} -> {op}" if indirect and var_name else op
        return ClassifiedProgram(family, label)
    return None


def _scan_var_command(
    rel_path: str,
    lineno: int,
    vname: str,
    rest: Sequence[str],
    var_map: dict[str, str | None],
    surface: YamlRunSurface | None,
) -> list[ShellHit]:
    if not vname or vname in _ALLOWED_PASSTHROUGH_VARS or vname not in var_map:
        return []
    resolved = var_map[vname]
    if resolved is None:
        return [
            ShellHit(
                path=rel_path,
                line=lineno,
                family=ToolFamily.DYNAMIC_UNRESOLVED,
                operation=f'"${vname}" (dynamic executable)',
                indirect=True,
                surface=surface,
                var_name=vname,
            )
        ]
    classified = _classify_program_and_args(
        resolved, rest, indirect=True, var_name=vname
    )
    if classified is None:
        return []
    return [
        ShellHit(
            path=rel_path,
            line=lineno,
            family=classified.family,
            operation=classified.operation,
            indirect=True,
            surface=surface,
            var_name=vname,
        )
    ]


def _scan_command_tokens(
    rel_path: str,
    lineno: int,
    tokens: Sequence[str],
    var_map: dict[str, str | None],
    surface: YamlRunSurface | None,
) -> list[ShellHit]:
    trimmed = _strip_command_wrappers(tokens)
    if not trimmed or trimmed[0] in _INERT_PRINT_BINS:
        return []
    head, rest = trimmed[0], trimmed[1:]

    var_match = _VAR_ONLY_RE.fullmatch(head)
    if var_match is not None:
        vname = var_match.group(1) or var_match.group(2) or ""
        return _scan_var_command(rel_path, lineno, vname, rest, var_map, surface)

    classified = _classify_program_and_args(head, rest, indirect=False)
    if classified is None:
        return []
    return [
        ShellHit(
            path=rel_path,
            line=lineno,
            family=classified.family,
            operation=classified.operation,
            indirect=False,
            surface=surface,
        )
    ]


def _try_consume_assignment(
    segment: Sequence[str],
    raw_line: str,
    outer_line: str,
    var_map: dict[str, str | None],
) -> bool:
    if len(segment) == 1:
        candidate = raw_line.strip() if ";" not in outer_line else segment[0]
        return _record_var_assignment(candidate, var_map)
    if len(segment) == 2 and segment[0] in _DECL_PREFIXES:
        return _record_var_assignment(" ".join(segment), var_map)
    return False


def _scan_subshell_bodies(
    rel_path: str,
    lineno: int,
    bodies: Sequence[str],
    var_map: dict[str, str | None],
    surface: YamlRunSurface | None,
) -> list[ShellHit]:
    found: list[ShellHit] = []
    for sub_body in bodies:
        for sub_cmd in _split_shell_commands(sub_body):
            found.extend(
                _scan_command_tokens(rel_path, lineno, sub_cmd, var_map, surface)
            )
    return found


def scan_shell_lines(
    rel_path: str,
    numbered_lines: Sequence[NumberedLine],
    *,
    surface: YamlRunSurface | None = None,
) -> list[ShellHit]:
    """Scan numbered shell lines for raw/indirect tool invocations."""
    var_map: dict[str, str | None] = {}
    hits: list[ShellHit] = []
    seen: set[HitDedupKey] = set()

    def _add_all(items: Sequence[ShellHit]) -> None:
        for hit in items:
            key = HitDedupKey(hit.line, hit.family, hit.operation)
            if key not in seen:
                seen.add(key)
                hits.append(hit)

    for item in _join_continuations(numbered_lines):
        extracted = _extract_cmd_substs(item.text)
        sub_bodies = list(extracted.bodies) + [
            m.group(1) for m in _BACKTICK_RE.finditer(extracted.outer)
        ]
        _add_all(
            _scan_subshell_bodies(rel_path, item.lineno, sub_bodies, var_map, surface)
        )
        outer_line = _BACKTICK_RE.sub("__SUB__", extracted.outer)
        for segment in _split_shell_commands(outer_line):
            if _try_consume_assignment(segment, item.text, outer_line, var_map):
                continue
            _add_all(
                _scan_command_tokens(rel_path, item.lineno, segment, var_map, surface)
            )

    return sorted(hits, key=lambda h: (h.line, tool_family_wire(h.family), h.operation))


def scan_yaml_source(rel_path: str, text: str) -> list[ShellHit]:
    """Scan all ``run:`` blocks in a YAML workflow or composite action."""
    hits: list[ShellHit] = []
    for block in extract_yaml_run_blocks(text):
        hits.extend(scan_shell_lines(rel_path, block.lines, surface=block.surface))
    return sorted(hits, key=lambda h: (h.line, tool_family_wire(h.family), h.operation))


def scan_shell_source(rel_path: str, text: str) -> list[ShellHit]:
    """Scan a shell script file for raw/indirect tool invocations."""
    numbered = [
        NumberedLine(idx + 1, line) for idx, line in enumerate(text.splitlines())
    ]
    return scan_shell_lines(rel_path, numbered, surface=None)
