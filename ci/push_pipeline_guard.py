#!/usr/bin/env python3
"""Pre-push pipeline health circuit-breaker guard for `./push` (soldr#5415).

Queries latest completed `ci.yml` (`main`) and non-dry-run `auto-release.yml`
runs via `gh api` with a strict 5-second timeout. Fails open with a one-line
warning when offline, unauthenticated, or timed out so offline dev never breaks.

When `main` CI or `Auto Release` is red, prints a loud banner naming the
failing run URL(s) and `soldr-pipeline-triage` command, and exits 2 unless the
caller passes `--pipeline-fix`, sets `SOLDR_PUSH_ALLOW_RED_MAIN=1`, or is on a
pipeline-fix branch (`fix/ci-*`, `fix/release-*`, `fix/pipeline-*`).
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import asyncio
import sys
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import NamedTuple

_CI_DIR = Path(__file__).resolve().parent
_ROOT = _CI_DIR.parent
for _path in (_ROOT / "src", _CI_DIR):
    if str(_path) not in sys.path:
        sys.path.insert(0, str(_path))

import fleet_patch_lease  # noqa: E402  # pylint: disable=wrong-import-position
import pipeline_health  # noqa: E402  # pylint: disable=wrong-import-position
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncGitClient,
    AsyncGitError,
    AsyncGitOptions,
    ProbeDeadline,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

GUARD_TIMEOUT_SECS = 5.0
EXIT_ALLOW = 0
EXIT_BLOCK_RED = 2
ALLOW_RED_MAIN_ENV_NAME = "SOLDR_PUSH_ALLOW_RED_MAIN"
SKIP_FLAGS = frozenset({"--dry-run", "--prove-only", "-h", "--help"})
PIPELINE_FIX_BRANCH_PREFIXES: tuple[str, ...] = (
    "fix/ci-",
    "fix/release-",
    "fix/pipeline-",
)


class GuardOutcome(Enum):
    """Decision returned by the pre-push pipeline guard."""

    SKIPPED = "skipped"
    ALLOW_GREEN = "allow_green"
    ALLOW_DEGRADED = "allow_degraded"
    ALLOW_OVERRIDE = "allow_override"
    ALLOW_FAIL_OPEN = "allow_fail_open"
    BLOCK_RED_PIPELINE = "block_red_pipeline"


class OverrideKind(Enum):
    """Reason the caller was allowed past a red-pipeline check."""

    NONE = "none"
    PIPELINE_FIX_FLAG = "pipeline_fix_flag"
    ENV_OVERRIDE = "env_override"
    FIX_BRANCH = "fix_branch"


@dataclass(frozen=True)
class GuardEnvConfig:
    """Typed environment inputs parsed once at the CLI boundary."""

    allow_red_main: bool
    remote_gate_active: bool


@dataclass(frozen=True)
class GuardDecision:
    """Typed result of evaluating the pre-push pipeline health guard."""

    outcome: GuardOutcome
    exit_code: int
    override: OverrideKind
    message: str
    failing_urls: tuple[str, ...] = ()
    verdict: pipeline_health.PipelineVerdict | None = None
    next_action: pipeline_health.NextAction = pipeline_health.NextAction.NONE
    remediation: str = ""


def load_guard_env(env: Mapping[str, str] | None = None) -> GuardEnvConfig:
    """Parse process environment into a frozen GuardEnvConfig once at the boundary."""
    snap = _env.snapshot() if env is None else env
    return GuardEnvConfig(
        allow_red_main=_env.flag_value(snap.get(ALLOW_RED_MAIN_ENV_NAME, "")),
        remote_gate_active=_env.flag(EnvKey.SOLDR_REMOTE_GATE, snap),
    )


def is_pipeline_fix_branch(branch: str) -> bool:
    """Return True when branch matches an authorized pipeline-fix prefix."""
    cleaned = branch.strip()
    return any(cleaned.startswith(prefix) for prefix in PIPELINE_FIX_BRANCH_PREFIXES)


async def current_branch_async(repo_root: Path) -> str:
    """Return the active git branch name, or empty string if unavailable."""
    try:
        return await AsyncGitClient(
            repo_root, AsyncGitOptions(deadline=ProbeDeadline.FAST)
        ).current_branch()
    except AsyncGitError:
        return ""


def current_branch(repo_root: Path) -> str:
    return asyncio.run(current_branch_async(repo_root))


def should_skip_guard(
    argv: Sequence[str],
    *,
    remote_gate_active: bool = False,
) -> bool:
    """Return True when `./push` should skip the pre-push pipeline guard."""
    return remote_gate_active or any(arg in SKIP_FLAGS for arg in argv)


def resolve_override(
    *,
    pipeline_fix: bool,
    allow_red_env: bool,
    branch: str,
) -> OverrideKind:
    """Determine whether the caller holds a valid red-pipeline override."""
    if pipeline_fix:
        return OverrideKind.PIPELINE_FIX_FLAG
    if allow_red_env:
        return OverrideKind.ENV_OVERRIDE
    if is_pipeline_fix_branch(branch):
        return OverrideKind.FIX_BRANCH
    return OverrideKind.NONE


def _format_red_banner(report: pipeline_health.FastHealthReport) -> str:
    lines = [
        "========================================================================",
        "STOP-THE-LINE: Refusing ./push because the forge-ci/soldr pipeline is RED",
        f"  Cause: {report.summary}",
    ]
    for url in report.failing_urls:
        lines.append(f"  Failing run: {url}")
    if report.probe_error is not None:
        lines.append(f"  Incomplete probe warning: {report.probe_error}")
    if report.remediation:
        lines.append(f"  Next: {report.remediation}")
    lines.extend(
        [
            "  Triage first: uv run --no-project python ci/pipeline_health.py",
            "  If this branch fixes the red pipeline, re-run with: ./push --pipeline-fix",
            "  (or set SOLDR_PUSH_ALLOW_RED_MAIN=1, or use a fix/ci-* / fix/release-* / fix/pipeline-* branch)",
            "========================================================================",
        ]
    )
    return "\n".join(lines)


def _format_degraded_warning(report: pipeline_health.FastHealthReport) -> str:
    next_step = (
        report.remediation
        or "Run `uv run --no-project python ci/pipeline_health.py` to verify pipeline health."
    )
    if report.probe_error is not None:
        return (
            "push-pipeline-guard: warning: unable to verify pipeline health "
            f"(DEGRADED, not green): {report.summary}; proceeding fail-open. "
            f"Next: {next_step}"
        )
    return (
        "push-pipeline-guard: warning: pipeline health incomplete "
        f"(DEGRADED, not green): {report.summary}; proceeding in degraded mode. "
        f"Next: {next_step}"
    )


def decide_from_report(report: pipeline_health.FastHealthReport) -> GuardDecision:
    """Purely map a FastHealthReport into a GuardDecision without losing failures."""
    match report.verdict:
        case pipeline_health.PipelineVerdict.RED_STOP_THE_LINE:
            return GuardDecision(
                outcome=GuardOutcome.BLOCK_RED_PIPELINE,
                exit_code=EXIT_BLOCK_RED,
                override=OverrideKind.NONE,
                message=_format_red_banner(report),
                failing_urls=report.failing_urls,
                verdict=report.verdict,
                next_action=report.next_action,
                remediation=report.remediation,
            )
        case pipeline_health.PipelineVerdict.DEGRADED:
            outcome = (
                GuardOutcome.ALLOW_FAIL_OPEN
                if report.probe_error is not None
                else GuardOutcome.ALLOW_DEGRADED
            )
            return GuardDecision(
                outcome=outcome,
                exit_code=EXIT_ALLOW,
                override=OverrideKind.NONE,
                message=_format_degraded_warning(report),
                failing_urls=report.failing_urls,
                verdict=report.verdict,
                next_action=report.next_action,
                remediation=report.remediation,
            )
        case pipeline_health.PipelineVerdict.GREEN:
            return GuardDecision(
                outcome=GuardOutcome.ALLOW_GREEN,
                exit_code=EXIT_ALLOW,
                override=OverrideKind.NONE,
                message="",
                failing_urls=(),
                verdict=report.verdict,
                next_action=pipeline_health.NextAction.NONE,
                remediation="",
            )


async def evaluate_push_guard_async(
    *,
    argv: Sequence[str] = (),
    pipeline_fix: bool = False,
    allow_red_env: bool = False,
    remote_gate_active: bool = False,
    branch: str = "",
    repo: str = pipeline_health.DEFAULT_REPO,
    runner: pipeline_health.CommandRunner = pipeline_health.default_runner,
    timeout: float = GUARD_TIMEOUT_SECS,
    lease_path: Path = fleet_patch_lease.DEFAULT_LEASE_PATH,
    clock: pipeline_health.Clock = pipeline_health.default_clock,
) -> GuardDecision:
    """Run the pre-push pipeline health check and return a GuardDecision."""
    if should_skip_guard(argv, remote_gate_active=remote_gate_active):
        return GuardDecision(
            outcome=GuardOutcome.SKIPPED,
            exit_code=EXIT_ALLOW,
            override=OverrideKind.NONE,
            message="",
        )

    override = resolve_override(
        pipeline_fix=pipeline_fix,
        allow_red_env=allow_red_env,
        branch=branch,
    )
    if override is not OverrideKind.NONE:
        return GuardDecision(
            outcome=GuardOutcome.ALLOW_OVERRIDE,
            exit_code=EXIT_ALLOW,
            override=override,
            message="",
        )

    report = await pipeline_health.probe_stop_the_line_fast_async(
        repo=repo,
        runner=runner,
        timeout=timeout,
        lease_path=lease_path,
        clock=clock,
    )
    return decide_from_report(report)


def evaluate_push_guard(
    *,
    argv: Sequence[str] = (),
    pipeline_fix: bool = False,
    allow_red_env: bool = False,
    remote_gate_active: bool = False,
    branch: str = "",
    repo: str = pipeline_health.DEFAULT_REPO,
    runner: pipeline_health.CommandRunner = pipeline_health.default_runner,
    timeout: float = GUARD_TIMEOUT_SECS,
    lease_path: Path = fleet_patch_lease.DEFAULT_LEASE_PATH,
    clock: pipeline_health.Clock = pipeline_health.default_clock,
) -> GuardDecision:
    return asyncio.run(
        evaluate_push_guard_async(
            argv=argv,
            pipeline_fix=pipeline_fix,
            allow_red_env=allow_red_env,
            remote_gate_active=remote_gate_active,
            branch=branch,
            repo=repo,
            runner=runner,
            timeout=timeout,
            lease_path=lease_path,
            clock=clock,
        )
    )


class _CliArgs(NamedTuple):
    repo: str
    repo_root: Path
    branch: str
    pipeline_fix: bool
    dry_run: bool
    prove_only: bool
    timeout: float


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _CliArgs:
    raw = parser.parse_args(argv)
    if (
        not isinstance(raw.repo, str)
        or not isinstance(raw.repo_root, Path)
        or not isinstance(raw.branch, str)
        or not isinstance(raw.pipeline_fix, bool)
        or not isinstance(raw.dry_run, bool)
        or not isinstance(raw.prove_only, bool)
        or not isinstance(raw.timeout, float)
    ):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(
        repo=raw.repo,
        repo_root=raw.repo_root,
        branch=raw.branch,
        pipeline_fix=raw.pipeline_fix,
        dry_run=raw.dry_run,
        prove_only=raw.prove_only,
        timeout=raw.timeout,
    )


async def _main_async(
    argv: Sequence[str] | None = None,
    *,
    runner: pipeline_health.CommandRunner = pipeline_health.default_runner,
    env_map: Mapping[str, str] | None = None,
) -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument("--repo", default=pipeline_health.DEFAULT_REPO)
    parser.add_argument("--repo-root", type=Path, default=_ROOT)
    parser.add_argument("--branch", default="")
    parser.add_argument("--pipeline-fix", action="store_true")
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument("--prove-only", action="store_true")
    parser.add_argument("--timeout", type=float, default=GUARD_TIMEOUT_SECS)
    args = _parse_cli_args(parser, list(argv) if argv is not None else None)

    forwarded_flags: list[str] = []
    if args.dry_run:
        forwarded_flags.append("--dry-run")
    if args.prove_only:
        forwarded_flags.append("--prove-only")

    env_cfg = load_guard_env(env_map)
    branch = args.branch or await current_branch_async(args.repo_root)
    decision = await evaluate_push_guard_async(
        argv=forwarded_flags,
        pipeline_fix=args.pipeline_fix,
        allow_red_env=env_cfg.allow_red_main,
        remote_gate_active=env_cfg.remote_gate_active,
        branch=branch,
        repo=args.repo,
        runner=runner,
        timeout=args.timeout,
        lease_path=args.repo_root / "ci" / "fleet-patch-lease.toml",
    )
    if decision.message:
        print(decision.message, file=sys.stderr)
    return decision.exit_code


def main(
    argv: Sequence[str] | None = None,
    *,
    runner: pipeline_health.CommandRunner = pipeline_health.default_runner,
    env: Mapping[str, str] | None = None,
) -> int:
    return asyncio.run(_main_async(argv, runner=runner, env_map=env))


if __name__ == "__main__":
    raise SystemExit(main())
