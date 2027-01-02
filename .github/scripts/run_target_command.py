"""Run a packaged target command under the target execution architecture."""

# pyright: strict

from __future__ import annotations

import argparse
import subprocess
from collections.abc import Sequence
from enum import Enum
from typing import NamedTuple, Protocol

EXECUTION_MODES = frozenset({"native", "x86_64-rosetta", "x86_64-recovery"})


class ExecutionMode(Enum):
    """Declared target execution architecture contract."""

    NATIVE = "native"
    X86_64_ROSETTA = "x86_64-rosetta"
    X86_64_RECOVERY = "x86_64-recovery"


# stringly: edge
def parse_execution_mode(raw: str) -> ExecutionMode:
    for member in ExecutionMode:
        if member.value == raw:
            return member
    raise ValueError(f"unsupported target execution mode: {raw!r}")


def command_argv(execution: str, command: Sequence[str]) -> list[str]:
    """Return the exact process argv for the declared execution contract.

    Only the two execution modes that run in-place on the same host (native,
    x86_64-rosetta) fit this shape: they are a static argv rewrite of the
    packaged command. x86_64-recovery instead ships work into a
    zackees/docker-mac-x64 Recovery guest as one whole boot-time script
    (soldr#3076) -- there is no per-command exec to rewrite an argv for, so
    callers in that mode never reach this function; see
    `ci/macos_recovery_run.py` and `_ci-target-run.yml` instead.
    """
    mode = parse_execution_mode(execution)
    if not command:
        raise ValueError("target command is required")
    if mode is ExecutionMode.X86_64_ROSETTA:
        return ["arch", "-x86_64", *command]
    if mode is ExecutionMode.X86_64_RECOVERY:
        raise ValueError(
            "x86_64-recovery has no per-command argv rewrite; it ships one "
            "whole guest script via ci/macos_recovery_run.py instead"
        )
    return list(command)


def strip_remainder_delimiter(command: Sequence[str]) -> list[str]:
    """Remove argparse's one separator without corrupting command arguments."""
    values = list(command)
    return values[1:] if values[:1] == ["--"] else values


class _CliArgs(NamedTuple):
    execution: str
    preflight: bool
    command: list[str]


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: Sequence[str] | None
) -> _CliArgs:
    raw = parser.parse_args(argv)
    if (
        not isinstance(raw.execution, str)
        or not isinstance(raw.preflight, bool)
        or not all(isinstance(item, str) for item in raw.command)
    ):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(
        execution=raw.execution,
        preflight=raw.preflight,
        command=raw.command,
    )


class RunArgv(Protocol):
    """`subprocess.run` for the packaged command; `check=True` is always passed."""

    def __call__(self, argv: list[str], /, *, check: bool) -> object: ...


def main(
    argv: Sequence[str] | None = None,
    *,
    run: RunArgv = subprocess.run,
) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--execution", choices=sorted(EXECUTION_MODES), required=True)
    parser.add_argument("--preflight", action="store_true")
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = _parse_cli_args(parser, argv)
    command = strip_remainder_delimiter(args.command)

    if args.preflight:
        command = ["/usr/bin/true"]
    try:
        argv = command_argv(args.execution, command)
    except ValueError as error:
        parser.error(str(error))
    run(argv, check=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
