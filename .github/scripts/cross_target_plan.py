#!/usr/bin/env python3
"""Typed target-facts planner for `.github/workflows/_ci-cross-build-linux.yml` (soldr#5418).

Replaces all 26 raw target-triple string checks and the duplicated 5-target
cook allowlist in `_ci-cross-build-linux.yml` with a single pure, stdlib-only,
unit-tested Stage-1 planner emitting flat boolean outputs.

Usage:
    python3 .github/scripts/cross_target_plan.py \
      --target "$TARGET" \
      --bootstrap-artifact "$BOOTSTRAP_ARTIFACT" \
      --forge-node-cache "$FORGE_NODE_CACHE" \
      --event-name "$GITHUB_EVENT_NAME" \
      --github-output "$GITHUB_OUTPUT"
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import sys
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import NamedTuple

STDLIB_PYTHON_FLOOR = (3, 10)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"cross_target_plan.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

_BOOT_ROOT = Path(__file__).resolve().parents[2]
for _p in (_BOOT_ROOT / "src", _BOOT_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
from _tools.targets import (  # noqa: E402  # pylint: disable=wrong-import-position
    TargetTriple as CanonicalTargetTriple,
)
from _tools.targets import (  # noqa: E402  # pylint: disable=wrong-import-position
    try_parse_target_triple,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

# Single source of truth for the `_ci-cross-build-linux.yml` cook allowlist
# (soldr#2996, soldr#3121, soldr#5418). Both `Prepare blessed target env for
# cook` and `Restore cooked dependency cache` consume `cook_enabled`.
COOK_ALLOWLIST: frozenset[CanonicalTargetTriple] = frozenset(
    {
        CanonicalTargetTriple.AARCH64_PC_WINDOWS_MSVC,
        CanonicalTargetTriple.X86_64_PC_WINDOWS_MSVC,
        CanonicalTargetTriple.X86_64_PC_WINDOWS_GNU,
        CanonicalTargetTriple.X86_64_UNKNOWN_LINUX_GNU,
        CanonicalTargetTriple.AARCH64_UNKNOWN_LINUX_GNU,
    }
)

COOK_ALLOWLIST_TRIPLES: frozenset[str] = frozenset(t.as_str() for t in COOK_ALLOWLIST)


class CrossEventKind(Enum):
    PULL_REQUEST = "pull_request"
    OTHER = "other"


# stringly: edge
def parse_target_triple(raw: str) -> CanonicalTargetTriple | None:
    return try_parse_target_triple(raw)


# stringly: edge
def parse_event_kind(raw: str) -> CrossEventKind:
    return (
        CrossEventKind.PULL_REQUEST
        if raw.strip().lower() == CrossEventKind.PULL_REQUEST.value
        else CrossEventKind.OTHER
    )


# stringly: edge
def parse_node_cache_enabled(raw: str) -> bool:
    return raw.strip() == "1"


# stringly: edge
def bool_wire(value: bool) -> str:
    return "true" if value else "false"


@dataclass(frozen=True)
class OutputEntry:
    key: str
    value: str


@dataclass(frozen=True)
class TargetFamilyFlags:
    is_windows_gnu: bool
    is_windows_msvc: bool
    is_linux_gnu: bool
    is_linux_musl: bool
    is_apple_darwin: bool


# stringly: edge
def classify_target_family(raw_target: str) -> TargetFamilyFlags:
    parsed = try_parse_target_triple(raw_target)
    if parsed is not None:
        return TargetFamilyFlags(
            is_windows_gnu=parsed.is_windows_gnu,
            is_windows_msvc=parsed.is_windows_msvc,
            is_linux_gnu=parsed.is_linux_gnu,
            is_linux_musl=parsed.is_linux_musl,
            is_apple_darwin=parsed.is_darwin,
        )
    cleaned = raw_target.strip()
    return TargetFamilyFlags(
        is_windows_gnu="pc-windows-gnu" in cleaned,
        is_windows_msvc="pc-windows-msvc" in cleaned,
        is_linux_gnu="unknown-linux-gnu" in cleaned,
        is_linux_musl="linux-musl" in cleaned,
        is_apple_darwin="apple-darwin" in cleaned,
    )


@dataclass(frozen=True)
class CrossTargetInput:
    target_raw: str
    has_bootstrap_artifact: bool
    forge_node_cache: bool
    event: CrossEventKind


@dataclass(frozen=True)
class CrossTargetPlan:
    is_windows_gnu: bool
    is_windows_msvc: bool
    is_linux_gnu: bool
    is_linux_musl: bool
    is_apple_darwin: bool
    restore_xwin_cache: bool
    save_xwin_cache_eligible: bool
    restore_apple_sdk_x64: bool
    restore_apple_sdk_arm64: bool
    save_apple_sdk_x64_eligible: bool
    save_apple_sdk_arm64_eligible: bool
    need_local_bootstrap: bool
    expose_bootstrap: bool
    cook_enabled: bool
    cook_save_profile: str
    build_local_gnu_proof_driver: bool
    run_glibc_container_smoke: bool
    run_windows_archive_roundtrip: bool

    def output_entries(self) -> tuple[OutputEntry, ...]:
        return (
            OutputEntry("is_windows_gnu", bool_wire(self.is_windows_gnu)),
            OutputEntry("is_windows_msvc", bool_wire(self.is_windows_msvc)),
            OutputEntry("is_linux_gnu", bool_wire(self.is_linux_gnu)),
            OutputEntry("is_linux_musl", bool_wire(self.is_linux_musl)),
            OutputEntry("is_apple_darwin", bool_wire(self.is_apple_darwin)),
            OutputEntry("restore_xwin_cache", bool_wire(self.restore_xwin_cache)),
            OutputEntry(
                "save_xwin_cache_eligible",
                bool_wire(self.save_xwin_cache_eligible),
            ),
            OutputEntry("restore_apple_sdk_x64", bool_wire(self.restore_apple_sdk_x64)),
            OutputEntry(
                "restore_apple_sdk_arm64", bool_wire(self.restore_apple_sdk_arm64)
            ),
            OutputEntry(
                "save_apple_sdk_x64_eligible",
                bool_wire(self.save_apple_sdk_x64_eligible),
            ),
            OutputEntry(
                "save_apple_sdk_arm64_eligible",
                bool_wire(self.save_apple_sdk_arm64_eligible),
            ),
            OutputEntry("need_local_bootstrap", bool_wire(self.need_local_bootstrap)),
            OutputEntry("expose_bootstrap", bool_wire(self.expose_bootstrap)),
            OutputEntry("cook_enabled", bool_wire(self.cook_enabled)),
            OutputEntry("cook_save_profile", self.cook_save_profile),
            OutputEntry(
                "build_local_gnu_proof_driver",
                bool_wire(self.build_local_gnu_proof_driver),
            ),
            OutputEntry(
                "run_glibc_container_smoke",
                bool_wire(self.run_glibc_container_smoke),
            ),
            OutputEntry(
                "run_windows_archive_roundtrip",
                bool_wire(self.run_windows_archive_roundtrip),
            ),
        )


def compute_cross_target_plan(inp: CrossTargetInput) -> CrossTargetPlan:
    """Compute every target-scoped gate boolean for `_ci-cross-build-linux.yml`."""
    triple = parse_target_triple(inp.target_raw)
    family = classify_target_family(inp.target_raw)
    can_save_sdk = inp.event is not CrossEventKind.PULL_REQUEST

    restore_xwin = (not inp.forge_node_cache) and family.is_windows_msvc
    restore_apple_x64 = (
        not inp.forge_node_cache
    ) and triple is CanonicalTargetTriple.X86_64_APPLE_DARWIN
    restore_apple_arm64 = (
        not inp.forge_node_cache
    ) and triple is CanonicalTargetTriple.AARCH64_APPLE_DARWIN

    blessed_bootstrap_target = family.is_apple_darwin or family.is_windows_msvc
    need_local_bootstrap = blessed_bootstrap_target and not inp.has_bootstrap_artifact
    expose_bootstrap = inp.has_bootstrap_artifact or blessed_bootstrap_target

    return CrossTargetPlan(
        is_windows_gnu=family.is_windows_gnu,
        is_windows_msvc=family.is_windows_msvc,
        is_linux_gnu=family.is_linux_gnu,
        is_linux_musl=family.is_linux_musl,
        is_apple_darwin=family.is_apple_darwin,
        restore_xwin_cache=restore_xwin,
        save_xwin_cache_eligible=restore_xwin and can_save_sdk,
        restore_apple_sdk_x64=restore_apple_x64,
        restore_apple_sdk_arm64=restore_apple_arm64,
        save_apple_sdk_x64_eligible=restore_apple_x64 and can_save_sdk,
        save_apple_sdk_arm64_eligible=restore_apple_arm64 and can_save_sdk,
        need_local_bootstrap=need_local_bootstrap,
        expose_bootstrap=expose_bootstrap,
        cook_enabled=triple is not None and triple in COOK_ALLOWLIST,
        # Only the source-built bootstrap soldr knows the `cook` profile. Empty
        # is a valid spelling of `full` for the released one.
        cook_save_profile="cook" if inp.has_bootstrap_artifact else "",
        build_local_gnu_proof_driver=family.is_linux_gnu
        and not inp.has_bootstrap_artifact,
        run_glibc_container_smoke=triple
        is CanonicalTargetTriple.X86_64_UNKNOWN_LINUX_GNU,
        run_windows_archive_roundtrip=triple
        is CanonicalTargetTriple.X86_64_PC_WINDOWS_MSVC,
    )


def _write_outputs(path: Path, entries: tuple[OutputEntry, ...]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("a", encoding="utf-8") as handle:
        for entry in entries:
            handle.write(f"{entry.key}={entry.value}\n")


class _CliArgs(NamedTuple):
    target: str
    bootstrap_artifact: str
    forge_node_cache: str
    event_name: str
    github_output: str


def parse_cli_args(parser: argparse.ArgumentParser, argv: list[str] | None) -> _CliArgs:
    raw = parser.parse_args(argv)
    return _CliArgs(
        target=raw.target,
        bootstrap_artifact=raw.bootstrap_artifact,
        forge_node_cache=raw.forge_node_cache,
        event_name=raw.event_name,
        github_output=raw.github_output,
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", required=True)
    parser.add_argument("--bootstrap-artifact", default="")
    parser.add_argument("--forge-node-cache", default="")
    parser.add_argument("--event-name", default="")
    parser.add_argument("--github-output", default="")
    args = parse_cli_args(parser, argv)

    env = _env.snapshot()
    event_name = args.event_name.strip() or env.get(EnvKey.GITHUB_EVENT_NAME.value, "")
    node_cache_raw = args.forge_node_cache.strip() or env.get("FORGE_NODE_CACHE", "")

    plan = compute_cross_target_plan(
        CrossTargetInput(
            target_raw=args.target,
            has_bootstrap_artifact=bool(args.bootstrap_artifact.strip()),
            forge_node_cache=parse_node_cache_enabled(node_cache_raw),
            event=parse_event_kind(event_name),
        )
    )
    entries = plan.output_entries()
    out = args.github_output.strip() or env.get(EnvKey.GITHUB_OUTPUT.value, "").strip()
    if out:
        _write_outputs(Path(out), entries)
    summary = ", ".join(f"{e.key}={e.value}" for e in entries)
    print(f"cross_target_plan ({args.target}): {summary}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
