#!/usr/bin/env python3
"""Run `soldr cargo audit` with soldr#3785's blocking policy.

A RustSec advisory is published by a third party at an arbitrary moment. With
an unconditional `cargo audit` gate, that moment turns every open PR red,
including PRs that touch no dependency (2026-10-15). The report is still
wanted everywhere; only *blocking* is scoped:

- **Blocks** on any event that is not a pull request (a push to `main`, a
  release-candidate dispatch, a schedule), so a new advisory surfaces on
  `main` promptly.
- **Blocks** on a pull request (or a local run) whose diff against the merge
  base changes `Cargo.lock` or any `Cargo.toml`: that PR owns its dependency
  graph.
- **Reports without blocking** on any other pull request, with a loud warning
  naming the policy.

`crates/soldr-cli/src/ci_test/audit_policy.rs` applies the same policy inside
`soldr ci-test`; `ci/audit-policy-cases.json` holds the cases both must pass
(soldr#5201). The copy stays because this gate runs the host's released soldr.

Fails closed: if the merge base or the diff cannot be computed, a finding
blocks.

Usage:
    python .github/scripts/audit_policy.py --base-ref origin/main
"""

# pyright: strict

from __future__ import annotations

import argparse
import asyncio
import sys
from collections.abc import Awaitable, Callable, Sequence
from enum import Enum
from pathlib import Path
from typing import NamedTuple, Protocol

# File-backed capture (PY-003): no capture-then-wait through a pipe.
_ROOT = Path(__file__).resolve().parents[2]
for _p in (_ROOT / "src", _ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncGitClient,
    AsyncGitError,
    AsyncSoldrClient,
    AsyncSoldrManifest,
    DiffHead,
    Revision,
    SoldrCargoAudit,
    SoldrCargoRequest,
    StdioMode,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

AUDIT_COMMAND = AsyncSoldrManifest().render(SoldrCargoRequest(SoldrCargoAudit())).argv


def is_dependency_manifest(path: str) -> bool:
    name = path.replace("\\", "/").rsplit("/", 1)[-1]
    return name in ("Cargo.lock", "Cargo.toml")


async def changed_paths(base_ref: str) -> list[str] | None:
    """Paths changed since the merge base with `base_ref`, or None on error."""
    git = AsyncGitClient(Path.cwd())
    try:
        merge_base = await git.merge_base(Revision(base_ref), Revision("HEAD"))
        paths = await git.diff_paths(
            Revision(merge_base.value),
            DiffHead(),
            nul_terminated=True,
            no_renames=True,
        )
    except (AsyncGitError, ValueError) as exc:
        print(f"audit policy: cannot diff against {base_ref}: {exc}", file=sys.stderr)
        return None
    return list(paths)


class _WorkflowEvent(Enum):
    PULL_REQUEST = "pull_request"
    OTHER = "other"


# stringly: edge
def _parse_workflow_event(raw: str | None) -> _WorkflowEvent:
    return (
        _WorkflowEvent.PULL_REQUEST if raw == "pull_request" else _WorkflowEvent.OTHER
    )


def finding_blocks(event: str | None, changed: Sequence[str] | None) -> bool:
    """Whether a failing audit fails this run (see module docstring)."""

    if event and _parse_workflow_event(event) is not _WorkflowEvent.PULL_REQUEST:
        return True
    if changed is None:
        return True
    return any(is_dependency_manifest(path) for path in changed)


NON_BLOCKING_WARNING_BODY = (
    "cargo audit reported advisories, but this change touches no "
    "Cargo.lock/Cargo.toml, so it does not block (soldr#3785). It blocks on "
    "main, on release candidates, and on any PR that changes dependencies."
)


def render_non_blocking_warning(*, github_actions: bool) -> str:
    """Format the non-blocking advisory warning (soldr#5798).

    Only emit a GitHub Actions ``::warning::`` workflow command when running
    under GitHub Actions so local runs and tests never leak PR annotations.
    """
    if github_actions:
        return f"::warning::{NON_BLOCKING_WARNING_BODY}"
    return f"audit policy: warning: {NON_BLOCKING_WARNING_BODY}"


class HasReturncode(Protocol):
    @property
    def returncode(self) -> int: ...


class CargoRunner(Protocol):
    """`AsyncSoldrClient`: runs a `cargo` subcommand and reports its exit code."""

    async def cargo(
        self, command: SoldrCargoAudit, /, *, stdio_mode: StdioMode, check: bool
    ) -> HasReturncode: ...


async def run_audit(make_client: Callable[[], CargoRunner] = AsyncSoldrClient) -> int:
    result = await make_client().cargo(
        SoldrCargoAudit(), stdio_mode=StdioMode.INHERIT, check=False
    )
    return result.returncode


# stringly: edge
def _is_non_pr_event(event: str | None) -> bool:
    return bool(event) and event != "pull_request"


class CliArgs(NamedTuple):
    base_ref: str


def parse_cli(argv: list[str] | None) -> CliArgs:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-ref", default="origin/main")
    raw = parser.parse_args(argv)
    return CliArgs(base_ref=raw.base_ref)


async def _main_async(
    argv: list[str] | None = None,
    *,
    audit: Callable[[], Awaitable[int]] = run_audit,
    diff: Callable[
        [str], Awaitable[list[str] | None] | list[str] | None
    ] = changed_paths,
) -> int:
    args = parse_cli(argv)

    code = await audit()
    if code == 0:
        return 0
    event = _env.get(EnvKey.GITHUB_EVENT_NAME) or None
    if _is_non_pr_event(event):
        changed = None
    else:
        raw_changed = diff(args.base_ref)
        changed = (
            await raw_changed if isinstance(raw_changed, Awaitable) else raw_changed
        )
    if finding_blocks(event, changed):
        return code
    print(
        render_non_blocking_warning(
            github_actions=_env.foreign_flag(EnvKey.GITHUB_ACTIONS)
        ),
        file=sys.stderr,
    )
    return 0


def main(
    argv: list[str] | None = None,
    *,
    audit: Callable[[], Awaitable[int]] = run_audit,
    diff: Callable[
        [str], Awaitable[list[str] | None] | list[str] | None
    ] = changed_paths,
) -> int:
    return asyncio.run(_main_async(argv, audit=audit, diff=diff))


if __name__ == "__main__":
    raise SystemExit(main())
