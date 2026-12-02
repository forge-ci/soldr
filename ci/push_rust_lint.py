"""Run all-target Rust lint (fmt, Clippy, Dylint) through `soldr lint`."""

from __future__ import annotations

import os
import subprocess
import time
from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path

from crate_graph import changed_paths
from cross_dylint import skip_reason

ROOT = Path(__file__).resolve().parent.parent

SOLDR_LINT_COMMAND: tuple[str, ...] = (
    "soldr",
    "lint",
    "rust",
    "--check",
    "--cross-dylint",
)
SOLDR_LINT_HOST_DYLINT_COMMAND: tuple[str, ...] = (
    "soldr",
    "lint",
    "rust",
    "--check",
)


@dataclass(frozen=True, slots=True)
class EnvVar:
    """Single key/value environment entry."""

    key: str
    value: str


@dataclass(frozen=True, slots=True)
class LintEnv:
    """Cleaned subprocess environment for `soldr lint`."""

    entries: tuple[EnvVar, ...]

    @classmethod
    def from_environ(cls, base: Mapping[str, str] | None = None) -> LintEnv:
        # Strip porcelain mode so `soldr lint` can delegate cleanly to a paired
        # Forge CI worker and stream full diagnostics on failure.
        source = os.environ if base is None else base
        return cls(
            entries=tuple(
                EnvVar(key=key, value=value)
                for key, value in source.items()
                if key != "SOLDR_PORCELAIN"
            )
        )

    def get(self, key: str) -> str | None:
        for entry in self.entries:
            if entry.key == key:
                return entry.value
        return None


@dataclass(frozen=True, slots=True)
class LintPlan:
    """Selected `soldr lint` invocation and any cross-Dylint skip proof."""

    command: tuple[str, ...]
    skip_reason: str | None


def rust_lint_command(include_cross_dylint: bool = True) -> tuple[str, ...]:
    """Return the canonical `soldr lint` attestation command."""
    return (
        SOLDR_LINT_COMMAND if include_cross_dylint else SOLDR_LINT_HOST_DYLINT_COMMAND
    )


def select_lint_plan(root: Path, changed: list[str] | None) -> LintPlan:
    """Choose full or host-only Dylint `soldr lint` on proof (soldr#3787, #4519)."""
    if os.environ.get("SOLDR_PUSH_RUST_LINT_NO_SKIP", "").strip() in {
        "1",
        "true",
        "yes",
    }:
        return LintPlan(command=rust_lint_command(True), skip_reason=None)
    reason = skip_reason(root, changed)
    if reason is None:
        return LintPlan(command=rust_lint_command(True), skip_reason=None)
    return LintPlan(command=rust_lint_command(False), skip_reason=reason)


def run_rust_lint() -> int:
    plan = select_lint_plan(ROOT, changed_paths(ROOT))
    if plan.skip_reason is not None:
        print(
            f"{plan.skip_reason} [omitting --cross-dylint]",
            flush=True,
        )
    lint_env = LintEnv.from_environ()
    print(f"soldr lint: starting ({' '.join(plan.command)})", flush=True)
    start = time.monotonic()
    status = subprocess.run(
        plan.command,
        env={entry.key: entry.value for entry in lint_env.entries},
        check=False,
    ).returncode
    print(
        f"soldr lint: exit {status} in {time.monotonic() - start:.2f}s",
        flush=True,
    )
    return status


if __name__ == "__main__":
    raise SystemExit(run_rust_lint())
