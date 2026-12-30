#!/usr/bin/env python3
"""Align bootstrap ``soldr`` driver builds with ``$source_soldr`` cache keys (soldr#5798).

Pre-0.9.71 bootstrap ``soldr`` binaries (including ``v0.9.70`` and older Dell
overrides) diverge from ``$source_soldr`` on two Cargo inputs during
``_build-and-test.yml``'s ``Build ci-test driver`` step, causing 100%
``context_not_found`` misses between ``Build ci-test driver`` and
``nextest-compile`` even when Forge codegen plugin SHA-256 digests align:

1. **Registry mirror drop (soldr#5688):** pre-0.9.71 bootstrap ``soldr`` places
   ``--config $FORGE_CARGO_MIRROR_CONFIG`` before ``build`` while
   ``target_lifecycle`` appends ``--config target.<triple>.lzma...`` after
   ``build``. Cargo's Clap parser drops pre-subcommand ``--config`` whenever a
   post-subcommand ``--config`` exists, splitting third-party registry source
   paths between ``index.crates.io-*`` and ``172.17.0.1-*``. Forwarding
   ``--config "$FORGE_CARGO_MIRROR_CONFIG"`` after ``build`` keeps the mirror
   active on both pre-0.9.71 and >=0.9.71 binaries.
2. **Linux ``--sysroot`` / ``libuuid`` rustflags drop (soldr#5770):** pre-0.9.71
   bootstrap ``soldr`` calls ``encoded_rustflags_for_prep`` before
   ``apply_plan_env`` and only inspects the first
   ``CARGO_TARGET_<TRIPLE>_RUSTFLAGS`` entry (``lzma``), dropping the second
   entry (``--sysroot`` + ``libuuid`` + ``link-self-contained=no``). Querying
   bootstrap ``soldr env --target <triple> --json`` and pre-exporting ONLY the
   target-scoped ``CARGO_TARGET_<TRIPLE>_RUSTFLAGS`` lets pre-0.9.71 merge both
   entries identically to ``$source_soldr`` without leaking host-global ``CC``,
   ``CXX``, or ``CARGO_ENCODED_RUSTFLAGS``.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import asyncio
import json
import os
import shlex
import subprocess
import sys
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import NamedTuple, cast

_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (_REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncCommandOutcome,
    AsyncCommandTransport,
    AsyncInvocationPlan,
    AsyncSoldrClient,
    AsyncSoldrError,
    AsyncSoldrOptions,
    CleanupState,
    PartialOutputStatus,
    PipeDrainState,
    SoldrEnvJsonRequest,
    TerminationReason,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

RunCmd = Callable[[list[str]], subprocess.CompletedProcess[str]]


@dataclass(frozen=True)
class BootstrapDriverPlan:
    """Typed alignment overrides for ``Build ci-test driver``."""

    rustflags_key: str
    rustflags_value: str | None
    mirror_config: Path | None


@dataclass(frozen=True)
class ParsedRustflags:
    """Typed parse result for one target rustflags entry from ``soldr env --json``."""

    value: str | None


def target_rustflags_env_key(target: str) -> str:
    """Return Cargo's ``CARGO_TARGET_<UPPER_TRIPLE>_RUSTFLAGS`` env var name."""
    normalized = target.strip().upper().replace("-", "_")
    return f"CARGO_TARGET_{normalized}_RUSTFLAGS"


def _split_flag_units(raw: str) -> list[str]:
    """Split rustflags into atomic units, keeping ``-C <opt>`` paired."""
    tokens = raw.split()
    units: list[str] = []
    idx = 0
    while idx < len(tokens):
        token = tokens[idx]
        if token == "-C" and idx + 1 < len(tokens):
            units.append(f"-C {tokens[idx + 1]}")
            idx += 2
        else:
            units.append(token)
            idx += 1
    return units


def coalesce_rustflags(existing: str | None, prepared: str | None) -> str | None:
    """Merge ``existing`` and ``prepared`` target rustflags without duplicate units."""
    ordered: list[str] = []
    seen: set[str] = set()
    for part in (existing, prepared):
        if not part:
            continue
        for unit in _split_flag_units(part):
            if unit not in seen:
                seen.add(unit)
                ordered.append(unit)
    if not ordered:
        return None
    return " ".join(ordered)


def _transport_from_run_cmd(
    run_cmd: RunCmd | None,
) -> AsyncCommandTransport | None:
    if run_cmd is None:
        return None

    async def _adapted(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        proc = run_cmd(list(plan.argv))
        return AsyncCommandOutcome(
            reason=TerminationReason.COMPLETED,
            returncode=proc.returncode,
            stdout=proc.stdout.encode("utf-8"),
            stderr=proc.stderr.encode("utf-8"),
            partial=PartialOutputStatus(
                stdout=PipeDrainState.COMPLETE,
                stderr=PipeDrainState.COMPLETE,
                cleanup=CleanupState.NOT_NEEDED,
            ),
            elapsed_secs=0.0,
        )

    return _adapted


# pyrighter: edge
def parse_soldr_env_rustflags(
    payload: str,
    rustflags_key: str,
) -> ParsedRustflags:
    """Parse ``rustflags_key`` from ``soldr env --target <t> --json`` stdout."""
    try:
        parsed_raw = cast(object, json.loads(payload))
    except json.JSONDecodeError:
        return ParsedRustflags(value=None)
    if not isinstance(parsed_raw, dict):
        return ParsedRustflags(value=None)
    parsed = cast(dict[object, object], parsed_raw)
    env_raw = parsed.get("env")
    if not isinstance(env_raw, dict):
        return ParsedRustflags(value=None)
    env_map = cast(dict[object, object], env_raw)
    value = env_map.get(rustflags_key)
    if not isinstance(value, str):
        return ParsedRustflags(value=None)
    stripped = value.strip()
    return ParsedRustflags(value=stripped or None)


def _resolve_readable_mirror(env: Mapping[str, str]) -> Path | None:
    raw = env.get(EnvKey.FORGE_CARGO_MIRROR_CONFIG.value, "").strip()
    if not raw:
        return None
    candidate = Path(raw)
    if candidate.is_file() and os.access(candidate, os.R_OK):
        return candidate
    return None


def resolve_bootstrap_driver_plan(
    *,
    target: str,
    soldr_bin: str = "soldr",
    existing_env: Mapping[str, str] | None = None,
    run_cmd: RunCmd | None = None,
) -> BootstrapDriverPlan:
    """Compute target-scoped rustflags and mirror config overrides for driver builds."""
    env: Mapping[str, str] = _env.snapshot() if existing_env is None else existing_env

    rustflags_key = target_rustflags_env_key(target)
    existing_flags = env.get(rustflags_key, "").strip() or None
    prepared_flags: str | None = None

    client = AsyncSoldrClient(
        AsyncSoldrOptions(program=soldr_bin),
        transport=_transport_from_run_cmd(run_cmd),
    )
    try:
        proc = asyncio.run(
            client.execute(SoldrEnvJsonRequest(target=target), check=False)
        )
    except (OSError, AsyncSoldrError) as exc:
        print(
            f"bootstrap_driver_env: warning: `{soldr_bin} env` failed to spawn ({exc}); continuing without rustflags pre-export",
            file=sys.stderr,
        )
        proc = None

    if proc is not None:
        if proc.returncode == 0:
            prepared_flags = parse_soldr_env_rustflags(proc.stdout, rustflags_key).value
        else:
            detail = (proc.stderr or proc.stdout).strip().splitlines()[:1]
            suffix = f": {detail[0]}" if detail else ""
            print(
                f"bootstrap_driver_env: note: `{soldr_bin} env --target {target} --json` exited {proc.returncode}{suffix}; continuing without rustflags pre-export",
                file=sys.stderr,
            )

    merged_flags = coalesce_rustflags(existing_flags, prepared_flags)
    mirror_config = _resolve_readable_mirror(env)
    return BootstrapDriverPlan(
        rustflags_key=rustflags_key,
        rustflags_value=merged_flags,
        mirror_config=mirror_config,
    )


def render_shell_exports(plan: BootstrapDriverPlan) -> str:
    """Render bash statements that apply ``plan`` in ``Build ci-test driver``."""
    lines: list[str] = []
    if plan.rustflags_value is not None:
        lines.append(f"export {plan.rustflags_key}={shlex.quote(plan.rustflags_value)}")
    if plan.mirror_config is not None:
        lines.append(
            f"driver_extra_args+=(--config {shlex.quote(str(plan.mirror_config))})"
        )
    return "\n".join(lines)


class _CliArgs(NamedTuple):
    target: str
    soldr_bin: str


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _CliArgs:
    raw = parser.parse_args(argv)
    if not isinstance(raw.target, str) or not isinstance(raw.soldr_bin, str):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(target=raw.target, soldr_bin=raw.soldr_bin)


def _parse_args(argv: list[str] | None) -> _CliArgs:
    parser = argparse.ArgumentParser(
        description="Emit bash overrides aligning bootstrap soldr driver builds with $source_soldr."
    )
    parser.add_argument(
        "--target",
        required=True,
        help="Rust target triple passed to Build ci-test driver.",
    )
    parser.add_argument(
        "--soldr-bin",
        default="soldr",
        help="Bootstrap soldr executable name or path (default: soldr).",
    )
    return _parse_cli_args(parser, argv)


def main(argv: list[str] | None = None) -> int:
    args = _parse_args(argv)
    plan = resolve_bootstrap_driver_plan(
        target=args.target,
        soldr_bin=args.soldr_bin,
    )
    output = render_shell_exports(plan)
    if output:
        print(output)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
