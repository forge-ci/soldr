#!/usr/bin/env -S uv run --no-project --script
"""PreToolUse hook: blocks bare Rust commands and bare python/pip.

All Rust toolchain commands (cargo, rustup, rustc, rustfmt, clippy-driver,
cargo-clippy, cargo-fmt, rustdoc, rust-gdb, rust-lldb, rust-analyzer) must
go through soldr. soldr resolves the project-pinned toolchain via rustup
and ensures every per-unit compile is routed through the soldr-managed
zccache.

All python must go through uv (ensures correct environment).

Leading env-var assignments (`FOO=bar baz=qux cargo build`) are stripped
before evaluation so they cannot be used as a backdoor around the policy.

Exit codes:
  0 - Allow (outputs JSON hookSpecificOutput to deny if needed)
"""

import json
import os
import re
import shlex
import sys
import time
from dataclasses import dataclass
from pathlib import Path
from typing import cast

_HOOKS_DIR = Path(__file__).resolve().parent
_ROOT = _HOOKS_DIR.parents[1]
for _entry in (_ROOT / "src", _ROOT / "ci", _HOOKS_DIR):
    if str(_entry) not in sys.path:
        sys.path.insert(0, str(_entry))

import pipeline_banner  # noqa: E402  # pylint: disable=wrong-import-position
import pipeline_health  # noqa: E402  # pylint: disable=wrong-import-position

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position

# Anything in this set, invoked bare, is denied. The user is expected to
# route through `soldr <tool> ...` (or `uv run --no-project soldr <tool> ...`).
RUST_TOOLS = {
    "cargo",
    "cargo-clippy",
    "cargo-fmt",
    "clippy-driver",
    "rustc",
    "rustdoc",
    "rustfmt",
    "rustup",
    "rust-gdb",
    "rust-lldb",
    "rust-analyzer",
}

PYTHON_TOOLS = {"python", "python3", "pip", "pip3"}
SHELL_TOOL_NAMES = {
    "Bash",
    "Shell",
    "PowerShell",
    "shell_command",
    "functions.shell_command",
}

# Shell control operators that end one top-level command and start another.
# `|` is intentionally absent — the hook has never split on pipes (a bare
# `cargo build | tee log` should still be blocked because `cargo` is the
# head of the pipeline; `grep foo | cargo install` slipping through is a
# pre-existing gap the shlex switch deliberately does not change).
SEGMENT_OPERATORS = {";", ";;", "&&", "||"}

UV_RUN_FLAGS_WITH_VALUES = {
    "--config-setting",
    "--directory",
    "--env-file",
    "--extra",
    "--find-links",
    "--from",
    "--group",
    "--index-url",
    "--no-extra",
    "--no-group",
    "--only-group",
    "--project",
    "--python",
    "--with",
    "--with-editable",
    "--with-requirements",
    "-m",
    "-p",
}
UV_RUN_REBUILD_GUARD_FLAGS = {"--no-project", "--no-sync", "--frozen"}

# Matches `IDENT=`, with optional digits/underscores after the first letter.
# Used to strip leading shell env-var assignments before evaluating the real
# command, so `RUSTUP_TOOLCHAIN=foo cargo build` is recognized as `cargo build`.
ENV_ASSIGN_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*=")

ADMIN_MERGE_OVERRIDE_ENV = "SOLDR_ALLOW_ADMIN_MERGE"
RED_PIPELINE_OVERRIDE_ENV = "SOLDR_PUSH_ALLOW_RED_MAIN"
CACHE_ENABLED_ENV = "SOLDR_CACHE_ENABLED"
BANNED_CACHE_DISABLE_ENV = "ZCCACHE_DISABLE"
BANNED_CACHE_DISABLE_ASSIGN_RE = re.compile(
    r"(?:\$env:)?\bZCCACHE_DISABLE\s*=",
    re.IGNORECASE,
)
BANNED_CACHE_DISABLE_REASON = (
    "Setting `ZCCACHE_DISABLE` is banned in soldr (forge-ci/soldr#5769): "
    "do not bypass the compile cache or daemon admission gate. Unset "
    "`ZCCACHE_DISABLE` and diagnose cache or daemon issues with "
    "`soldr daemon status` and `soldr logs paths`."
)
GH_GLOBAL_FLAGS_WITH_VALUES = frozenset({"-R", "--repo", "-H", "--hostname"})
ENV_FLAGS_WITH_VALUES = frozenset(
    {"-u", "--unset", "-C", "--chdir", "-S", "--split-string"}
)

NO_CACHE_REASON = (
    "`soldr --no-cache` and `SOLDR_CACHE_ENABLED=0` are forbidden as agent "
    "workarounds and are restricted to tests only. Disabling the compiler "
    "cache hides daemon/cache regressions and blows build budgets. Diagnose "
    "and fix the cache or daemon root cause instead (`soldr status`, "
    "`soldr daemon logs`, or check `~/.soldr/broker/`)."
)


@dataclass(frozen=True)
class _EnvAssignment:
    name: str
    value: str


@dataclass(frozen=True)
class _GuardBlock:
    tool: str
    reason: str


def _extract_env_assignments(tokens: list[str]) -> tuple[_EnvAssignment, ...]:
    """Return leading `KEY=VALUE` assignments from a shell segment."""
    found: list[_EnvAssignment] = []
    for token in tokens:
        if not ENV_ASSIGN_RE.match(token):
            break
        key, _, value = token.partition("=")
        found.append(_EnvAssignment(name=key, value=value))
    return tuple(found)


def _override_enabled(
    inline_assignments: tuple[_EnvAssignment, ...],
    env_name: str,
) -> bool:
    """True when an explicit break-glass env var is enabled inline or in process env."""
    for assignment in reversed(inline_assignments):
        if assignment.name == env_name:
            return _env.flag_value(assignment.value)
    raw = _env.snapshot().get(env_name, "")
    return _env.flag_value(raw)


def _gh_pr_subcommand_args(tokens: list[str], subcommand: str) -> list[str] | None:
    """Return args following `gh [global flags] pr <subcommand>`, or None."""
    if not tokens or tokens[0] != "gh":
        return None
    index = 1
    while index < len(tokens):
        token = tokens[index]
        if token == "|":
            return None
        if token in GH_GLOBAL_FLAGS_WITH_VALUES:
            index += 2
            continue
        if any(token.startswith(f"{flag}=") for flag in GH_GLOBAL_FLAGS_WITH_VALUES):
            index += 1
            continue
        if token.startswith("-"):
            index += 1
            continue
        break
    if (
        index + 1 < len(tokens)
        and tokens[index] == "pr"
        and tokens[index + 1] == subcommand
    ):
        rest: list[str] = []
        for token in tokens[index + 2 :]:
            if token == "|":
                break
            rest.append(token)
        return rest
    return None


def _has_flag(args: list[str], flag: str) -> bool:
    """Return True when `flag` is passed (supports `--flag` and `--flag=<truthy>`)."""
    prefix = f"{flag}="
    for token in args:
        if token == "--":
            return False
        if token == flag:
            return True
        if token.startswith(prefix):
            return not _env.is_off_value(token[len(prefix) :])
    return False


def _is_soldr_executable(token: str) -> bool:
    name = Path(token).name
    return name in {"soldr", "soldr.exe"}


@dataclass(frozen=True)
class _EnvCommandParts:
    assignments: tuple[_EnvAssignment, ...]
    remaining: list[str]


def _env_command_parts(tokens: list[str]) -> _EnvCommandParts:
    """Parse `env [flags] [KEY=VAL ...] [cmd ...]` into assignments and remaining tokens."""
    assignments: list[_EnvAssignment] = []
    index = 1
    while index < len(tokens):
        token = tokens[index]
        if token == "|":
            return _EnvCommandParts(assignments=tuple(assignments), remaining=[])
        if token == "--":
            index += 1
            break
        if token in ENV_FLAGS_WITH_VALUES:
            index += 2
            continue
        if token.startswith("-"):
            index += 1
            continue
        if ENV_ASSIGN_RE.match(token):
            key, _, value = token.partition("=")
            assignments.append(_EnvAssignment(name=key, value=value))
            index += 1
            continue
        break
    return _EnvCommandParts(assignments=tuple(assignments), remaining=tokens[index:])


def _soldr_args_in_segment(tokens: list[str]) -> list[str] | None:
    """Return arguments passed to a `soldr` invocation in this segment, or None."""
    if not tokens:
        return None
    if _is_soldr_executable(tokens[0]):
        return tokens[1:]
    if tokens[:2] == ["uv", "run"]:
        target = uv_run_target(tokens)
        if _is_soldr_executable(target):
            for idx in range(2, len(tokens)):
                if tokens[idx] == target:
                    return tokens[idx + 1 :]
    return None


def _disabled_cache_env_block(
    assignments: tuple[_EnvAssignment, ...],
) -> _GuardBlock | None:
    for assignment in assignments:
        if assignment.name == CACHE_ENABLED_ENV and _env.is_off_value(assignment.value):
            return _GuardBlock(
                tool=f"{CACHE_ENABLED_ENV}={assignment.value}",
                reason=NO_CACHE_REASON,
            )
    return None


def _export_assignments(tokens: list[str]) -> tuple[_EnvAssignment, ...]:
    out: list[_EnvAssignment] = []
    for token in tokens[1:]:
        if token == "|":
            break
        if ENV_ASSIGN_RE.match(token):
            key, _, value = token.partition("=")
            out.append(_EnvAssignment(name=key, value=value))
    return tuple(out)


def _check_no_cache_guard(
    tokens: list[str],
    inline_assignments: tuple[_EnvAssignment, ...],
) -> _GuardBlock | None:
    """Deny `soldr ... --no-cache` and `SOLDR_CACHE_ENABLED=0/false` workarounds."""
    if (block := _disabled_cache_env_block(inline_assignments)) is not None:
        return block

    if tokens and tokens[0] == "export":
        return _disabled_cache_env_block(_export_assignments(tokens))

    effective_tokens = tokens
    if tokens and tokens[0] == "env":
        parts = _env_command_parts(tokens)
        if (block := _disabled_cache_env_block(parts.assignments)) is not None:
            return block
        effective_tokens = parts.remaining

    soldr_args = _soldr_args_in_segment(effective_tokens)
    if soldr_args is None:
        return None
    for token in soldr_args:
        if token in {"|", "--"}:
            break
        if token == "--no-cache" or (
            token.startswith("--no-cache=")
            and not _env.is_off_value(token[len("--no-cache=") :])
        ):
            return _GuardBlock(tool="soldr --no-cache", reason=NO_CACHE_REASON)
    return None


def _check_gh_pr_guard(
    tokens: list[str],
    inline_assignments: tuple[_EnvAssignment, ...],
    *,
    pipeline_cache_path: Path | None = None,
    now_epoch: float | None = None,
) -> _GuardBlock | None:
    """Deny `gh pr merge --admin` unless break-glass is set, and guard Stop-the-Line."""
    merge_args = _gh_pr_subcommand_args(tokens, "merge")
    if merge_args is not None and _has_flag(merge_args, "--admin"):
        if not _override_enabled(inline_assignments, ADMIN_MERGE_OVERRIDE_ENV):
            return _GuardBlock(
                tool="gh pr merge --admin",
                reason=(
                    "Bypassing CI and the merge queue with `gh pr merge --admin` is "
                    "blocked by policy (soldr#5416). Enqueue normally with "
                    "`gh pr merge <pr> --auto --squash` instead. For an owner-authorized "
                    f"break-glass emergency, set `{ADMIN_MERGE_OVERRIDE_ENV}=1`."
                ),
            )

    if pipeline_cache_path is None:
        return None
    ready_args = _gh_pr_subcommand_args(tokens, "ready")
    auto_merge = merge_args is not None and _has_flag(merge_args, "--auto")
    if ready_args is None and not auto_merge:
        return None
    if _override_enabled(inline_assignments, RED_PIPELINE_OVERRIDE_ENV):
        return None
    record = pipeline_banner.read_fresh_cache(
        pipeline_cache_path,
        now_epoch=time.time() if now_epoch is None else now_epoch,
    )
    if (
        record is not None
        and record.verdict is pipeline_health.PipelineVerdict.RED_STOP_THE_LINE
    ):
        tool = "gh pr ready" if ready_args is not None else "gh pr merge --auto"
        urls = f" ({', '.join(record.failing_urls)})" if record.failing_urls else ""
        return _GuardBlock(
            tool=tool,
            reason=(
                f"STOP-THE-LINE active: {record.summary}{urls}. Run "
                "`uv run --no-project python ci/pipeline_health.py` first. "
                f"If this PR fixes the red pipeline, set `{RED_PIPELINE_OVERRIDE_ENV}=1`."
            ),
        )
    return None


def strip_env_prefix(tokens):
    """Return tokens with leading shell env-var assignments removed."""
    i = 0
    while i < len(tokens) and ENV_ASSIGN_RE.match(tokens[i]):
        i += 1
    return tokens[i:]


def tokenize_segments(command):
    """Yield the token list for each top-level shell segment in `command`.

    Uses `shlex` with `punctuation_chars=';&|'` so unquoted `;`, `&&`,
    `||` (and pipe runs) emerge as their own tokens while content
    inside single or double quotes stays in one token. That means
    `bash -c 'cargo build'` is a single segment headed by `bash` —
    the inner `cargo` lives inside a quoted argument and is invisible
    to the policy (it never reaches the host shell as a bare command).

    Malformed quoting falls back to the old regex behavior so the
    hook errs on the side of inspecting more, not less.
    """

    try:
        lex = shlex.shlex(command, posix=True, punctuation_chars=";&|")
        lex.whitespace_split = True
        tokens = list(lex)
    except ValueError:
        # Unclosed quote / other shlex parse error: fall back to the
        # legacy split-on-operators behavior so we still inspect each
        # rough segment instead of letting the whole command through.
        tokens = []
        for raw_seg in re.split(r"&&|\|\||;", command):
            tokens.extend(raw_seg.split())
            tokens.append(";")
        if tokens and tokens[-1] == ";":
            tokens.pop()

    current = []
    for token in tokens:
        if token in SEGMENT_OPERATORS:
            if current:
                yield current
            current = []
        else:
            current.append(token)
    if current:
        yield current


def uv_run_target(parts):
    """Return the uv-run command target after leading uv options.

    `parts` is the token list AFTER any env-var prefix has been stripped,
    starting with `uv run ...`.
    """
    index = 2
    while index < len(parts):
        token = parts[index]
        if token == "--":
            index += 1
            continue
        if token in UV_RUN_FLAGS_WITH_VALUES:
            index += 2
            continue
        if any(token.startswith(f"{flag}=") for flag in UV_RUN_FLAGS_WITH_VALUES):
            index += 1
            continue
        if token.startswith("-"):
            index += 1
            continue
        return token
    return ""


def uv_run_has_rebuild_guard(parts):
    """Return True if `uv run` itself carries a no-rebuild guard flag."""
    index = 2
    while index < len(parts):
        token = parts[index]
        if token == "--":
            return False
        if token in UV_RUN_REBUILD_GUARD_FLAGS:
            return True
        if token in UV_RUN_FLAGS_WITH_VALUES:
            index += 2
            continue
        if any(token.startswith(f"{flag}=") for flag in UV_RUN_FLAGS_WITH_VALUES):
            index += 1
            continue
        if token.startswith("-"):
            index += 1
            continue
        return False
    return False


TEST_RUNNER_REASON = (
    "Use `soldr test` instead of running test suites directly. "
    "`soldr test` runs the validated DAG, supports `-p`/`-E`/`-- <args>` "
    "filtering, and skips unchanged inputs. For a focused Python check, name "
    "the test files: `uv run --no-project --with pytest python -m pytest "
    "tests/test_x.py -k name`."
)


def _uv_pytest_args(tokens):
    """Return the arguments a `uv run ...` passes to pytest, or None.

    Covers `uv run pytest`, `uv run python -m pytest` and `uv run -m pytest`.
    A `--with pytest` requirement is not an invocation.
    """
    for index in range(2, len(tokens)):
        if tokens[index] != "pytest":
            continue
        previous = tokens[index - 1]
        if previous == "-m" or previous not in UV_RUN_FLAGS_WITH_VALUES:
            return tokens[index + 1 :]
    return None


def _is_focused_pytest(args):
    """True when pytest is given test files and no directory (soldr#5203).

    `soldr test` cannot filter a Python run, so naming files is the way to
    get one RED -> GREEN check. A directory, a glob or `$(...)` file list,
    or no path, is a suite run.
    """
    has_file = False
    for arg in args:
        if arg.startswith("|"):
            break
        path = arg.split("::", 1)[0]
        if os.path.isdir(path) or arg.startswith("$("):
            return False
        if path.endswith(".py"):
            if any(char in path for char in "*?{"):
                return False
            has_file = True
    return has_file


def _check_direct_test_runner(tokens):
    """Deny direct Rust/Python test runner invocations in favor of `soldr test`."""
    if not tokens:
        return None
    head = tokens[0]
    if head == "soldr":
        sub = tokens[1] if len(tokens) > 1 else ""
        if sub in {"nextest", "ci-test"}:
            return (f"soldr {sub}", TEST_RUNNER_REASON)
        if sub == "cargo" and len(tokens) > 2 and tokens[2] in {"test", "nextest"}:
            return (f"soldr cargo {tokens[2]}", TEST_RUNNER_REASON)
        return None
    if head in {"pytest", "./test", "ci/workspace_test.py"}:
        return (head, TEST_RUNNER_REASON)
    if head == "uv" and len(tokens) > 1 and tokens[1] == "run":
        target = uv_run_target(tokens)
        if target.endswith("/workspace_test.py"):
            return (target, TEST_RUNNER_REASON)
        if target in {"python", "python3"} and "ci/workspace_test.py" in tokens:
            return ("ci/workspace_test.py", TEST_RUNNER_REASON)
        pytest_args = _uv_pytest_args(tokens)
        if pytest_args is not None and not _is_focused_pytest(pytest_args):
            return ("pytest", TEST_RUNNER_REASON)
    return None


def _is_readonly_search_segment(tokens: list[str]) -> bool:
    """True for search commands like `git grep` / `rg` / `grep`."""
    if not tokens:
        return False
    if tokens[0] in {"grep", "rg", "ag", "ack"}:
        return True
    return tokens[:2] == ["git", "grep"]


def _check_banned_zccache_disable(
    segment_tokens: list[str],
    inline_assignments: tuple[_EnvAssignment, ...],
    tokens: list[str],
) -> _GuardBlock | None:
    """Deny any shell command that sets or exports `ZCCACHE_DISABLE` (soldr#5769)."""
    for assignment in inline_assignments:
        if assignment.name.upper() == BANNED_CACHE_DISABLE_ENV:
            return _GuardBlock(
                tool=BANNED_CACHE_DISABLE_ENV,
                reason=BANNED_CACHE_DISABLE_REASON,
            )
    if _is_readonly_search_segment(tokens):
        return None
    joined = " ".join(segment_tokens)
    if BANNED_CACHE_DISABLE_ASSIGN_RE.search(joined):
        return _GuardBlock(
            tool=BANNED_CACHE_DISABLE_ENV,
            reason=BANNED_CACHE_DISABLE_REASON,
        )
    return None


def check_command(  # noqa: C901
    command: str,
    *,
    pipeline_cache_path: Path | None = None,
    now_epoch: float | None = None,
):
    """Check a command string for forbidden bare invocations.

    Returns (tool, reason) if forbidden, None if allowed.
    """
    for segment_tokens in tokenize_segments(command):
        inline_assignments = _extract_env_assignments(segment_tokens)
        tokens = strip_env_prefix(segment_tokens)

        no_cache_guard = _check_no_cache_guard(tokens, inline_assignments)
        if no_cache_guard is not None:
            return (no_cache_guard.tool, no_cache_guard.reason)

        zccache_disable_guard = _check_banned_zccache_disable(
            segment_tokens,
            inline_assignments,
            tokens,
        )
        if zccache_disable_guard is not None:
            return (zccache_disable_guard.tool, zccache_disable_guard.reason)

        if not tokens:
            continue

        gh_guard = _check_gh_pr_guard(
            tokens,
            inline_assignments,
            pipeline_cache_path=pipeline_cache_path,
            now_epoch=now_epoch,
        )
        if gh_guard is not None:
            return (gh_guard.tool, gh_guard.reason)

        direct_test = _check_direct_test_runner(tokens)
        if direct_test is not None:
            return direct_test

        # `soldr <tool>` is the canonical direct entry point.
        if tokens[0] == "soldr":
            continue

        # `uv pip ...` is the canonical pip replacement — allow.
        if tokens[:2] == ["uv", "pip"]:
            continue

        first_word = tokens[0]

        # `uv run <something>` must opt out of auto-sync before it can
        # reach the project. The old `uv run cargo` console-script shim
        # remains blocked so Rust tooling has one canonical entry point.
        if tokens[:2] == ["uv", "run"]:
            run_target = uv_run_target(tokens)
            if run_target in RUST_TOOLS:
                return (
                    run_target,
                    f"Use `uv run --no-project soldr {run_target} ...` instead of "
                    f"`uv run {run_target} ...`. soldr resolves the project-pinned "
                    f"Rust toolchain via rustup.",
                )
            if not uv_run_has_rebuild_guard(tokens):
                return (
                    "uv run",
                    "Use `uv run --no-project ...`, `uv run --no-sync ...`, "
                    "or `uv run --frozen ...` instead of unguarded `uv run ...`. "
                    "Unguarded uv run can auto-sync this maturin project and "
                    "silently rebuild the native extension before the requested "
                    "dev-loop command starts.",
                )
            continue

        if first_word in RUST_TOOLS:
            return (
                first_word,
                f"Use `soldr {first_word} ...` or "
                f"`uv run --no-project soldr {first_word} ...` instead of bare "
                f"`{first_word}`. All Rust toolchain commands (cargo, rustup, "
                f"rustc, rustfmt, clippy-driver, cargo-clippy, cargo-fmt, "
                f"rustdoc, rust-gdb, rust-lldb, rust-analyzer) must go through "
                f"soldr -- including invocations with leading env-var "
                f"assignments like `FOO=bar {first_word} ...`.",
            )

        if first_word in PYTHON_TOOLS:
            if first_word.startswith("pip"):
                suggestion = (
                    f"uv pip {' '.join(tokens[1:])}"
                    if len(tokens) > 1
                    else "uv pip ..."
                )
                return (
                    first_word,
                    f"Use `{suggestion}` instead of bare `{first_word}`. "
                    f"All pip operations must go through uv.",
                )
            return (
                first_word,
                f"Use `uv run --no-project ...` instead of bare `{first_word}`. "
                f"All Python must be executed through uv.",
            )

    return None


def deny(reason):
    """Output a JSON deny response."""
    json.dump(
        {
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": reason,
            }
        },
        sys.stdout,
    )


def extract_command(data: object) -> str:
    """Best-effort extraction across shell tool event shapes."""
    if not isinstance(data, dict):
        return ""
    tool_input = cast(dict[str, object], data).get("tool_input", {})
    if not isinstance(tool_input, dict):
        return ""
    tool_map = cast(dict[str, object], tool_input)
    for key in ("command", "script", "cmd"):
        value = tool_map.get(key)
        if isinstance(value, str) and value.strip():
            return value
    return ""


def main():
    try:
        data = json.loads(sys.stdin.read().lstrip("\ufeff"))
    except json.JSONDecodeError:
        sys.exit(0)

    tool_name = data.get("tool_name", "")
    if tool_name not in SHELL_TOOL_NAMES:
        sys.exit(0)

    command = extract_command(data)
    if not command:
        sys.exit(0)

    result = check_command(
        command,
        pipeline_cache_path=pipeline_banner.default_cache_path(),
    )
    if result:
        _, reason = result
        deny(reason)

    sys.exit(0)


if __name__ == "__main__":
    main()
