#!/usr/bin/env python3
"""Perf/benchmark workflow gate — two modes, one check on recent main activity.

The perf-matrix and benchmark-stats workflows are expensive (build + bench +
publish, ~30-60 min a piece). Firing them on every push to main during
active development produces per-commit noise that swamps the between-day
trend they're meant to track. Never firing them on quiet-only days means we
miss the trend entirely. This gate reconciles the two.

## Modes

* `push` (default): skip when the last non-bot commit on main is
  YOUNGER than `--hours` (default 24). Rationale: a busy day is
  already producing benchmark noise; suppress the per-merge triggers
  and let the nightly cron capture the day's cumulative trend.
* `schedule`: run when there WAS at least one non-bot commit on main
  in the last `--hours`. Rationale: on a day that had activity there
  is something new to benchmark, so the nightly cron fires; on a
  quiet day, skip cleanly.

The two modes read the same signal (age of the newest non-bot commit)
and simply invert its interpretation. Both write `should_run=<bool>` and
`reason=<text>` to `$GITHUB_OUTPUT`.

When Git history lookup fails (e.g., exit 128 `bad revision` or shallow
checkout failure), the gate NEVER mislabels the failure as a quiet day: it
surfaces bounded, sanitized Git stderr with ref, history limit, checkout-depth
advice, and a reproduction command, and exits non-zero (soldr#5457).

## Bot classifiers

An author email counts as bot-authored when it matches any of:
    * `github-actions[bot]@...` — the default GHA identity for
      `${{ secrets.GITHUB_TOKEN }}` pushes.
    * `actions@github.com` — legacy GHA push identity.
    * `noreply@github.com` — used by some Squash/Merge web flows and by
      programmatic pushes via the GitHub API.
    * `renovate[bot]` / `dependabot[bot]` — dependency-update bots.
    * `soldr-release-bot` — hypothetical future release automation
      identity.

`noreply@anthropic.com` (Claude's co-author trailer) is NOT classified as
bot: it appears only in the co-author trailer of commits whose primary
author is a real user, and `git log --format=%ae` reports the AUTHOR
email, not co-author trailers.

## Usage

    python3 .github/scripts/perf_gate.py --mode push     --hours 24
    python3 .github/scripts/perf_gate.py --mode schedule --hours 24

Exits 0 on a valid activity decision; exits 1 on a Git history lookup error.

## Bypass rules baked in the caller

The workflow YAML is responsible for the trivial bypasses:
    * `workflow_dispatch` runs bypass the gate entirely (explicit
      human request).
    * On perf-matrix, `perf/**` and `evaluate/**` branch pushes also
      bypass (feature-branch iteration).

The script only handles the `push:main` and `schedule` code paths.
"""

# pyright: strict

from __future__ import annotations

import argparse
import asyncio
import re
import shlex
import sys
import time
from collections.abc import Iterable
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import NamedTuple

STDLIB_PYTHON_FLOOR = (3, 10)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"perf_gate.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

# Use typed Git client without an installed Python dependency.
_BOOT_ROOT = Path(__file__).resolve().parents[2]
for _p in (_BOOT_ROOT / "src", _BOOT_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncGitClient,
    AsyncGitError,
    AsyncGitManifest,
    AsyncGitOptions,
    OptionalLocks,
    Revision,
)
from _tools.async_git_manifest import (  # noqa: E402  # pylint: disable=wrong-import-position
    LogTimestampsAuthorsRequest,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

MAX_GIT_STDERR_CHARS = 400

BOT_EMAIL_PATTERNS: tuple[re.Pattern[str], ...] = (
    re.compile(r"^github-actions\[bot\]@", re.IGNORECASE),
    re.compile(r"^actions@github\.com$", re.IGNORECASE),
    re.compile(r"^noreply@github\.com$", re.IGNORECASE),
    re.compile(r"renovate\[bot\]", re.IGNORECASE),
    re.compile(r"dependabot\[bot\]", re.IGNORECASE),
    re.compile(r"soldr-release-bot", re.IGNORECASE),
)

_ANSI_ESCAPE_RE = re.compile(r"\x1b\[[0-9;?]*[A-Za-z]")
_URL_CREDENTIALS_RE = re.compile(r"(https?://)([^/\s@]+)@")
_GITHUB_TOKEN_RE = re.compile(
    r"\b(?:gh[pousr]_[A-Za-z0-9_]+|github_pat_[A-Za-z0-9_]+)\b"
)
_AUTH_HEADER_RE = re.compile(
    r"(?i)\b(authorization:\s*(?:bearer|basic)\s+|bearer\s+)(\S+)"
)
_CONTROL_CHAR_RE = re.compile(r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]")


class GateMode(Enum):
    """Supported workflow trigger modes for perf_gate."""

    PUSH = "push"
    SCHEDULE = "schedule"
    DISPATCH = "workflow_dispatch"


class HistoryLookupStatus(Enum):
    """Outcome of querying recent Git history."""

    OK = "ok"
    FAILED = "failed"


class GateVerdict(Enum):
    """Typed outcome of evaluating the perf activity gate."""

    RUN = "run"
    SKIP = "skip"
    HISTORY_ERROR = "history_error"


# stringly: edge
def parse_gate_mode(raw: str) -> GateMode:
    for member in GateMode:
        if member.value == raw:
            return member
    raise ValueError(f"unknown perf gate mode: {raw!r}")


def is_bot(email: str) -> bool:
    email = email.strip()
    return any(p.search(email) for p in BOT_EMAIL_PATTERNS)


@dataclass(frozen=True)
class Commit:
    """One commit's unix timestamp and author email."""

    unix_ts: int
    author_email: str


@dataclass(frozen=True)
class HistoryLookupFailure:
    """Structured diagnostic for a failed Git history lookup (soldr#5457)."""

    ref: str
    limit: int
    checkout_depth: int | None
    returncode: int | None
    stderr_excerpt: str
    repro_command: str
    checkout_advice: str
    message: str


@dataclass(frozen=True)
class HistoryLookupResult:
    """Result of running `git log` for activity evaluation."""

    status: HistoryLookupStatus
    commits: tuple[Commit, ...]
    failure: HistoryLookupFailure | None = None


@dataclass(frozen=True)
class GateDecision:
    """Final gate decision emitted by `evaluate_gate`."""

    verdict: GateVerdict
    should_run: bool
    detail: str
    failure: HistoryLookupFailure | None = None


def sanitize_git_stderr(
    raw: str | None, *, max_chars: int = MAX_GIT_STDERR_CHARS
) -> str:
    """Redact credentials, strip control codes, and bound Git stderr length."""
    if not raw:
        return "<empty stderr>"
    cleaned = _ANSI_ESCAPE_RE.sub("", raw)
    cleaned = _URL_CREDENTIALS_RE.sub(r"\1***@", cleaned)
    cleaned = _GITHUB_TOKEN_RE.sub("***", cleaned)
    cleaned = _AUTH_HEADER_RE.sub(r"\1***", cleaned)
    cleaned = _CONTROL_CHAR_RE.sub("", cleaned)
    lines = [" ".join(line.split()) for line in cleaned.splitlines()]
    compact = " | ".join(line for line in lines if line)
    if not compact:
        return "<empty stderr>"
    if max_chars > 0 and len(compact) > max_chars:
        omitted = len(compact) - max_chars
        return f"{compact[:max_chars].rstrip()} ... [truncated {omitted} chars]"
    return compact


def build_repro_command(limit: int, ref: str) -> str:
    """Return a copy-pasteable `git log` reproduction command."""
    plan = AsyncGitManifest(
        Path.cwd(), AsyncGitOptions(locks=OptionalLocks.GIT_DEFAULT)
    ).render(LogTimestampsAuthorsRequest(ref=Revision(ref), limit=limit))
    return shlex.join(plan.argv)


def build_checkout_advice(ref: str, limit: int, checkout_depth: int | None) -> str:
    """Return actionable checkout-depth and ref advice for history failures."""
    recommended_depth = max(limit + 50, 250)
    if checkout_depth is not None:
        return (
            f"Checkout configured fetch-depth={checkout_depth} for history "
            f"limit={limit}; verify ref '{ref}' is fetched locally or raise "
            f"actions/checkout fetch-depth (at least {recommended_depth}, or "
            "fetch-depth: 0 for full history)."
        )
    return (
        f"Verify ref '{ref}' exists in the checkout and that actions/checkout "
        f"fetch-depth is deep enough for history limit={limit} (recommended "
        f"fetch-depth: {recommended_depth}, or fetch-depth: 0 for full history)."
    )


async def lookup_main_commits(
    limit: int, ref: str, *, checkout_depth: int | None = None
) -> HistoryLookupResult:
    """Run `git log` and return parsed commits or a structured failure."""
    repro = build_repro_command(limit, ref)
    advice = build_checkout_advice(ref, limit, checkout_depth)
    try:
        proc = await AsyncGitClient(
            Path.cwd(), AsyncGitOptions(locks=OptionalLocks.GIT_DEFAULT)
        ).log_timestamps_authors_outcome(Revision(ref), limit=limit)
    except (AsyncGitError, OSError, ValueError) as exc:
        detail = exc.detail if isinstance(exc, AsyncGitError) else str(exc)
        stderr_excerpt = sanitize_git_stderr(detail)
        message = (
            "perf-gate: git history lookup failed (NOT a quiet day) — "
            f"could not invoke git for ref={ref!r}, limit={limit}: "
            f"{stderr_excerpt}. {advice} Reproduce with: {repro}"
        )
        return HistoryLookupResult(
            status=HistoryLookupStatus.FAILED,
            commits=(),
            failure=HistoryLookupFailure(
                ref=ref,
                limit=limit,
                checkout_depth=checkout_depth,
                returncode=None,
                stderr_excerpt=stderr_excerpt,
                repro_command=repro,
                checkout_advice=advice,
                message=message,
            ),
        )

    if proc.returncode != 0:
        stderr_text = proc.stderr.decode("utf-8", errors="replace")
        stderr_excerpt = sanitize_git_stderr(stderr_text)
        message = (
            "perf-gate: git history lookup failed (NOT a quiet day) — "
            f"git exited {proc.returncode} for ref={ref!r}, limit={limit}; "
            f"stderr: {stderr_excerpt}. {advice} Reproduce with: {repro}"
        )
        return HistoryLookupResult(
            status=HistoryLookupStatus.FAILED,
            commits=(),
            failure=HistoryLookupFailure(
                ref=ref,
                limit=limit,
                checkout_depth=checkout_depth,
                returncode=proc.returncode,
                stderr_excerpt=stderr_excerpt,
                repro_command=repro,
                checkout_advice=advice,
                message=message,
            ),
        )

    commits: list[Commit] = []
    stdout_text = proc.stdout.decode("utf-8", errors="replace")
    for line in stdout_text.splitlines():
        ts_str, sep, email = line.partition("|")
        if not sep:
            continue
        try:
            commits.append(Commit(int(ts_str), email))
        except ValueError:
            continue
    return HistoryLookupResult(
        status=HistoryLookupStatus.OK,
        commits=tuple(commits),
        failure=None,
    )


async def walk_main_commits(limit: int, ref: str) -> Iterable[Commit]:
    """Yield a `Commit` for the most recent `limit` commits on `ref`."""
    result = await lookup_main_commits(limit, ref)
    if result.status is HistoryLookupStatus.FAILED and result.failure is not None:
        raise RuntimeError(result.failure.message)
    return result.commits


async def evaluate_gate(
    mode: GateMode,
    hours: int,
    limit: int,
    ref: str,
    *,
    now: int | None = None,
    checkout_depth: int | None = None,
) -> GateDecision:
    """Evaluate whether a perf workflow should run for `(mode, hours, limit, ref)`."""
    lookup = await lookup_main_commits(limit, ref, checkout_depth=checkout_depth)
    if lookup.status is HistoryLookupStatus.FAILED and lookup.failure is not None:
        return GateDecision(
            verdict=GateVerdict.HISTORY_ERROR,
            should_run=False,
            detail=lookup.failure.message,
            failure=lookup.failure,
        )

    current_ts = int(time.time()) if now is None else now
    cutoff_ts = current_ts - hours * 3600

    latest_human_ts: int | None = None
    latest_human_email: str | None = None
    for commit in lookup.commits:
        if is_bot(commit.author_email):
            continue
        latest_human_ts = commit.unix_ts
        latest_human_email = commit.author_email
        break

    if latest_human_ts is None:
        # No non-bot commit in the walk window — no signal either way.
        # Push mode: extremely quiet, safe to run.
        # Schedule mode: nothing new to benchmark, skip.
        if mode is GateMode.SCHEDULE:
            return GateDecision(
                verdict=GateVerdict.SKIP,
                should_run=False,
                detail=(
                    f"No non-bot commit in the last {limit} main commits — "
                    "nothing new to benchmark; skipping nightly perf run."
                ),
            )
        return GateDecision(
            verdict=GateVerdict.RUN,
            should_run=True,
            detail=(
                f"No non-bot commit in the last {limit} main commits — "
                "quiet enough to proceed with perf run."
            ),
        )

    hours_ago = (current_ts - latest_human_ts) // 3600
    had_recent_activity = latest_human_ts >= cutoff_ts

    if mode is GateMode.SCHEDULE:
        if had_recent_activity:
            return GateDecision(
                verdict=GateVerdict.RUN,
                should_run=True,
                detail=(
                    f"Nightly cron: last non-bot commit was {hours_ago}h ago "
                    f"({latest_human_email}); < {hours}h. Day had activity, "
                    "proceeding with perf run."
                ),
            )
        return GateDecision(
            verdict=GateVerdict.SKIP,
            should_run=False,
            detail=(
                f"Nightly cron: last non-bot commit was {hours_ago}h ago "
                f"({latest_human_email}); >= {hours}h. Quiet day, "
                "nothing new to benchmark; skipping."
            ),
        )

    if had_recent_activity:
        return GateDecision(
            verdict=GateVerdict.SKIP,
            should_run=False,
            detail=(
                f"Push:main: last non-bot commit was {hours_ago}h ago "
                f"({latest_human_email}); < {hours}h. Active burst — "
                "skipping perf run; the nightly cron will capture today's trend."
            ),
        )
    return GateDecision(
        verdict=GateVerdict.RUN,
        should_run=True,
        detail=(
            f"Push:main: last non-bot commit was {hours_ago}h ago "
            f"({latest_human_email}); >= {hours}h. Post-quiet window, "
            "proceeding with perf run."
        ),
    )


def emit_output(should_run: bool, reason: str) -> None:
    print(reason)
    out_path = _env.get(EnvKey.GITHUB_OUTPUT)
    if not out_path:
        return
    with open(out_path, "a", encoding="utf-8") as fh:
        fh.write(f"should_run={'true' if should_run else 'false'}\n")
        # Reason is a single line by construction.
        fh.write(f"reason={reason}\n")


def emit_history_failure(failure: HistoryLookupFailure) -> None:
    """Emit structured error annotation, stderr detail, and step summary."""
    print(f"::error::{failure.message}")
    print(failure.message, file=sys.stderr)
    summary_path = _env.get(EnvKey.GITHUB_STEP_SUMMARY)
    if not summary_path:
        return
    depth_display = (
        str(failure.checkout_depth)
        if failure.checkout_depth is not None
        else "unspecified"
    )
    rc_display = (
        str(failure.returncode) if failure.returncode is not None else "spawn-error"
    )
    with open(summary_path, "a", encoding="utf-8") as fh:
        fh.write(
            "\n### Perf activity gate failed (Git history lookup error — NOT a quiet day)\n\n"
            "| Field | Value |\n"
            "| --- | --- |\n"
            f"| ref | `{failure.ref}` |\n"
            f"| history limit | `{failure.limit}` |\n"
            f"| checkout fetch-depth | `{depth_display}` |\n"
            f"| git exit code | `{rc_display}` |\n"
            f"| git stderr (sanitized) | `{failure.stderr_excerpt}` |\n"
            f"| checkout-depth advice | {failure.checkout_advice} |\n"
            f"| reproduce | `{failure.repro_command}` |\n"
        )


class _CliArgs(NamedTuple):
    mode: GateMode
    hours: int
    limit: int
    ref: str
    checkout_depth: int | None


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _CliArgs:
    raw = parser.parse_args(argv)
    if (
        not isinstance(raw.mode, str)
        or not isinstance(raw.hours, int)
        or not isinstance(raw.limit, int)
        or not isinstance(raw.ref, str)
        or not isinstance(raw.checkout_depth, int | None)
    ):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(
        mode=parse_gate_mode(raw.mode),
        hours=raw.hours,
        limit=raw.limit,
        ref=raw.ref,
        checkout_depth=raw.checkout_depth,
    )


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=(__doc__ or "").split("\n\n", 1)[0])
    ap.add_argument(
        "--mode",
        choices=tuple(mode.value for mode in GateMode),
        default="push",
        help="push (default): skip when there was recent activity. "
        "schedule: run when there was recent activity.",
    )
    ap.add_argument(
        "--hours",
        type=int,
        default=24,
        help="Size of the recent-activity window.",
    )
    ap.add_argument(
        "--limit",
        type=int,
        default=200,
        help="Number of recent commits to walk (bounds the git log call).",
    )
    ap.add_argument(
        "--ref",
        default="HEAD",
        help="Git ref to walk. Defaults to HEAD (which is `main` when the "
        "workflow triggered on push:main or schedule with a checkout of main).",
    )
    ap.add_argument(
        "--checkout-depth",
        type=int,
        default=None,
        help="Configured actions/checkout fetch-depth for diagnostic advice.",
    )
    args = _parse_cli_args(ap, argv)
    if args.mode is GateMode.DISPATCH:
        emit_output(True, "bypass: workflow_dispatch")
        return 0
    decision = asyncio.run(
        evaluate_gate(
            args.mode,
            args.hours,
            args.limit,
            args.ref,
            checkout_depth=args.checkout_depth,
        )
    )
    if decision.verdict is GateVerdict.HISTORY_ERROR and decision.failure is not None:
        emit_history_failure(decision.failure)
        return 1

    emit_output(decision.should_run, decision.detail)
    return 0


if __name__ == "__main__":
    sys.exit(main())
