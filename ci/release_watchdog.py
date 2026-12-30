#!/usr/bin/env python3
"""6-hourly CB-6 release-blackout watchdog & weekly dry-run canary (soldr#5465).

Two stdlib-only subcommands designed for ``forge-quick`` (256 MiB cgroup,
``timeout-minutes: 5``):

1. ``watchdog`` — evaluates CB-6 (``Auto Release`` continuously red >= 24h,
   unpublished ``Cargo.toml`` version >= 48h, or expired/invalid 48h
   ``ci/fleet-patch-lease.toml``) and manages one idempotent ``stop-the-line``
   tracking issue.
2. ``canary`` — validates the weekly ``dry_run=true`` release planner,
   execution contract, enriched build matrix, and Dell uncapped concurrency
   contract end-to-end.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import asyncio
import json
import sys
from collections.abc import Sequence
from dataclasses import dataclass
from datetime import datetime
from enum import Enum
from pathlib import Path
from typing import NamedTuple, NoReturn, cast

STDLIB_PYTHON_FLOOR = (3, 11)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"release_watchdog.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

_CI_DIR = Path(__file__).resolve().parent
_ROOT = _CI_DIR.parent
_SCRIPTS_DIR = _ROOT / ".github" / "scripts"
for _path in (_ROOT / "src", _CI_DIR, _SCRIPTS_DIR):
    if str(_path) not in sys.path:
        sys.path.insert(0, str(_path))

import fleet_patch_lease as _lease  # noqa: E402  # pylint: disable=wrong-import-position
import pipeline_health as _ph  # noqa: E402  # pylint: disable=wrong-import-position
import release_completeness as _comp  # noqa: E402  # pylint: disable=wrong-import-position
import release_plan as _plan  # noqa: E402  # pylint: disable=wrong-import-position
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncGhOptions,
    AsyncGitHubError,
    AsyncGitHubMutationClient,
    AsyncGitHubReadClient,
    IssueNumber,
    IssueStateFilter,
    RepoSlug,
    WorkflowFile,
    async_transport_from_timed_runner,
    default_async_transport,
)

from soldr._env import flag_value as _parse_bool_flag  # noqa: E402

WATCHDOG_ISSUE_TITLE = (
    "stop-the-line: release blackout / fleet-patch lease watchdog (CB-6)"
)
WATCHDOG_LABEL = "stop-the-line"


def _assert_never(value: NoReturn) -> NoReturn:
    raise AssertionError(f"unexpected value: {value!r}")


class WatchdogCommand(Enum):
    """CLI subcommand for ``ci/release_watchdog.py``."""

    WATCHDOG = "watchdog"
    CANARY = "canary"


class WatchdogActionKind(Enum):
    """Idempotent GitHub issue action decided from CB-6 status."""

    NOOP = "noop"
    OPEN_ISSUE = "open_issue"
    COMMENT_EXISTING = "comment_existing"
    CLOSE_RESOLVED = "close_resolved"


# stringly: edge
def parse_watchdog_command(raw: str) -> WatchdogCommand:
    cleaned = raw.strip().lower()
    for member in WatchdogCommand:
        if member.value == cleaned:
            return member
    raise ValueError(f"unknown release_watchdog command: {raw!r}")


@dataclass(frozen=True)
class ExistingWatchdogIssue:
    """An already-open CB-6 stop-the-line tracking issue, if any."""

    number: int
    title: str
    html_url: str


@dataclass(frozen=True)
class WatchdogIssueInput:
    """Eagerly parsed inputs for pure watchdog issue reconciliation."""

    signal: _ph.SignalReport
    existing_issue: ExistingWatchdogIssue | None
    repo: str
    checked_at: str


@dataclass(frozen=True)
class WatchdogIssueAction:
    """Pure decision describing what issue mutation (if any) to perform."""

    kind: WatchdogActionKind
    issue_number: int | None
    title: str
    body: str


@dataclass(frozen=True)
class CanaryCheckInput:
    """Eagerly collected release-planner artifacts for pure canary verification."""

    plan: _plan.ReleasePlan
    raw_target_count: int
    enriched_matrix: tuple[_plan.EnrichedMatrixRow, ...]
    execution_failures: tuple[str, ...]
    dell_concurrency: _plan.BuildConcurrencyDecision
    hosted_concurrency: _plan.BuildConcurrencyDecision


@dataclass(frozen=True)
class CanaryCheckResult:
    """Pure verdict from the weekly dry-run release-planner canary."""

    ok: bool
    failures: tuple[str, ...]
    summary: str


def plan_watchdog_issue_action(inp: WatchdogIssueInput) -> WatchdogIssueAction:
    """Decide idempotent single-issue alert action from CB-6 signal state."""
    is_red = inp.signal.level is _ph.SignalLevel.RED
    existing = inp.existing_issue
    if is_red:
        url_lines = "\n".join(f"- {url}" for url in inp.signal.urls)
        url_block = f"\n\nRelevant runs:\n{url_lines}" if url_lines else ""
        body = (
            f"Automated 6-hourly CB-6 watchdog check at `{inp.checked_at}` "
            f"for `{inp.repo}` detected a release-blackout or 48h fleet-patch "
            f"lease violation:\n\n"
            f"- **Signal:** `{inp.signal.code.value}` ({inp.signal.title})\n"
            f"- **Summary:** {inp.signal.summary}"
            f"{url_block}\n\n"
            "Per Stop-the-Line policy (`AGENTS.md` / `soldr#5465`), halt feature "
            "PRs and restore green `Auto Release` (and retire any expired "
            "`ci/fleet-patch-lease.toml`)."
        )
        if existing is None:
            return WatchdogIssueAction(
                kind=WatchdogActionKind.OPEN_ISSUE,
                issue_number=None,
                title=WATCHDOG_ISSUE_TITLE,
                body=body,
            )
        return WatchdogIssueAction(
            kind=WatchdogActionKind.COMMENT_EXISTING,
            issue_number=existing.number,
            title=existing.title,
            body=body,
        )
    if existing is not None:
        return WatchdogIssueAction(
            kind=WatchdogActionKind.CLOSE_RESOLVED,
            issue_number=existing.number,
            title=existing.title,
            body=(
                f"Resolved at `{inp.checked_at}`: CB-6 is now `OK` "
                f"({inp.signal.summary}). Closing automated stop-the-line alert."
            ),
        )
    return WatchdogIssueAction(
        kind=WatchdogActionKind.NOOP,
        issue_number=None,
        title="",
        body="",
    )


def evaluate_canary(inp: CanaryCheckInput) -> CanaryCheckResult:
    """Validate weekly dry-run release-planner invariants purely on dataclass."""
    failures: list[str] = []
    if inp.raw_target_count == 0 or len(inp.enriched_matrix) != inp.raw_target_count:
        failures.append(
            f"enriched matrix count {len(inp.enriched_matrix)} != raw target count "
            f"{inp.raw_target_count}"
        )
    if inp.execution_failures:
        failures.extend(f"execution-contract: {err}" for err in inp.execution_failures)
    if not inp.plan.dry_run:
        failures.append("canary plan must have dry_run=True")
    if not inp.plan.should_release:
        failures.append("canary plan must have should_release=True")
    if (
        inp.plan.should_publish_github_release
        or inp.plan.should_publish_pypi
        or inp.plan.should_publish_npm
    ):
        failures.append("canary dry_run plan must never enable registry publication")
    if not inp.plan.should_sign_windows:
        failures.append("main-ref dry_run canary must keep Windows signing enabled")
    if inp.dell_concurrency.policy is not _plan.ConcurrencyPolicy.UNCAPPED:
        failures.append("Dell release runners must remain UNCAPPED (soldr#5465)")
    if (
        inp.hosted_concurrency.policy is not _plan.ConcurrencyPolicy.HOSTED_CAP
        or inp.hosted_concurrency.cargo_build_jobs != _plan.HOSTED_RELEASE_BUILD_JOBS
        or inp.hosted_concurrency.soldr_jobs != _plan.HOSTED_RELEASE_BUILD_JOBS
    ):
        failures.append("hosted 4-vCPU fallback must retain safe job cap = 2")
    if failures:
        return CanaryCheckResult(
            ok=False,
            failures=tuple(failures),
            summary=f"release dry-run canary FAILED ({len(failures)} gap(s))",
        )
    return CanaryCheckResult(
        ok=True,
        failures=(),
        summary=(
            f"release dry-run canary OK: {len(inp.enriched_matrix)} targets, "
            "execution contract verified, Dell concurrency uncapped"
        ),
    )


# stringly: edge
def parse_existing_watchdog_issue(payload: str) -> ExistingWatchdogIssue | None:
    try:
        parsed: object = json.loads(payload)
    except json.JSONDecodeError:
        return None
    if not isinstance(parsed, list):
        return None
    for item in cast(list[object], parsed):
        if not isinstance(item, dict):
            continue
        row = cast(dict[str, object], item)
        if "pull_request" in row:
            continue
        title = row.get("title")
        number = row.get("number")
        html_url = row.get("html_url")
        if (
            isinstance(title, str)
            and title.strip() == WATCHDOG_ISSUE_TITLE
            and isinstance(number, int)
            and not isinstance(number, bool)
        ):
            return ExistingWatchdogIssue(
                number=number,
                title=title.strip(),
                html_url=html_url if isinstance(html_url, str) else "",
            )
    return None


@dataclass(frozen=True)
class CanaryGateInput:
    """Typed Stage-1 input deciding whether the weekly canary job runs."""

    schedule: str
    run_canary_input: bool


WEEKLY_CANARY_CRON = "0 6 * * 0"


def should_run_canary(inp: CanaryGateInput) -> bool:
    """Return True on the Sunday 06:00 UTC schedule or explicit manual dispatch."""
    return inp.schedule.strip() == WEEKLY_CANARY_CRON or inp.run_canary_input


def _write_canary_output(path: Path, run_canary: bool) -> None:
    with path.open("a", encoding="utf-8") as fh:
        fh.write(f"run_canary={'true' if run_canary else 'false'}\n")


async def _apply_watchdog_action(
    gh_mut: AsyncGitHubMutationClient, action: WatchdogIssueAction
) -> None:
    match action.kind:
        case WatchdogActionKind.NOOP:
            pass
        case WatchdogActionKind.OPEN_ISSUE:
            try:
                await gh_mut.create_issue(action.title, action.body)
            except AsyncGitHubError:
                pass
        case WatchdogActionKind.COMMENT_EXISTING:
            if action.issue_number is not None:
                try:
                    await gh_mut.comment_issue(
                        IssueNumber(action.issue_number), action.body
                    )
                except AsyncGitHubError:
                    pass
        case WatchdogActionKind.CLOSE_RESOLVED:
            if action.issue_number is not None:
                try:
                    await gh_mut.close_issue(
                        IssueNumber(action.issue_number), comment=action.body
                    )
                except AsyncGitHubError:
                    pass
        case _:
            _assert_never(action.kind)


class _WatchdogArgs(NamedTuple):
    repo: str
    lease_file: Path
    timeout: float
    dry_run: bool
    fail_on_red: bool
    schedule: str
    run_canary: str
    github_output: str


class _CanaryArgs(NamedTuple):
    pass


def _parse_watchdog_args(raw: argparse.Namespace) -> _WatchdogArgs:
    if (
        not isinstance(raw.repo, str)
        or not isinstance(raw.lease_file, Path)
        or not isinstance(raw.timeout, float)
        or not isinstance(raw.dry_run, bool)
        or not isinstance(raw.fail_on_red, bool)
        or not isinstance(raw.schedule, str)
        or not isinstance(raw.run_canary, str)
        or not isinstance(raw.github_output, str)
    ):
        raise ValueError("Invalid parsed watchdog arguments")
    return _WatchdogArgs(
        repo=raw.repo,
        lease_file=raw.lease_file,
        timeout=raw.timeout,
        dry_run=raw.dry_run,
        fail_on_red=raw.fail_on_red,
        schedule=raw.schedule,
        run_canary=raw.run_canary,
        github_output=raw.github_output,
    )


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _WatchdogArgs | _CanaryArgs:
    raw = parser.parse_args(argv)
    match parse_watchdog_command(raw.command):
        case WatchdogCommand.WATCHDOG:
            return _parse_watchdog_args(raw)
        case WatchdogCommand.CANARY:
            return _CanaryArgs()


async def _run_watchdog_async(
    args: _WatchdogArgs,
    *,
    runner: _ph.CommandRunner,
    clock: _ph.Clock,
) -> int:
    now: datetime = clock()
    checked_at = now.strftime("%Y-%m-%dT%H:%M:%SZ")
    gh_opts = AsyncGhOptions(repo=RepoSlug.parse(args.repo), deadline_secs=args.timeout)
    transport = (
        default_async_transport
        if runner is _ph.default_runner
        else async_transport_from_timed_runner(runner, default_timeout=args.timeout)
    )
    gh_read = AsyncGitHubReadClient(gh_opts, transport=transport)
    gh_mut = AsyncGitHubMutationClient(gh_opts, transport=transport)

    release_raw = await gh_read.api_list_workflow_runs_raw(
        WorkflowFile("auto-release.yml"), per_page=10
    )
    runs = (
        _ph.parse_workflow_runs(release_raw, "auto-release.yml")
        if release_raw is not None
        else ()
    )
    lease_input = _lease.load_lease_input(args.lease_file, now=now)
    signal = _ph.evaluate_cb6_release_blackout(
        _ph.ReleaseBlackoutInput(
            auto_release_runs=runs,
            fleet_patch_lease=lease_input,
            now=now,
        )
    )
    issues_raw = await gh_read.api_list_issues_raw(
        state=IssueStateFilter.OPEN, per_page=100
    )
    existing = (
        parse_existing_watchdog_issue(issues_raw) if issues_raw is not None else None
    )
    action = plan_watchdog_issue_action(
        WatchdogIssueInput(
            signal=signal,
            existing_issue=existing,
            repo=args.repo,
            checked_at=checked_at,
        )
    )
    print(f"CB-6 [{_signal_level_wire(signal.level)}]: {signal.summary}")
    print(f"watchdog action: {_action_kind_wire(action.kind)}")

    run_canary = should_run_canary(
        CanaryGateInput(
            schedule=args.schedule,
            run_canary_input=_parse_bool_flag(args.run_canary),
        )
    )
    if args.github_output.strip():
        _write_canary_output(Path(args.github_output), run_canary)

    if not args.dry_run:
        await _apply_watchdog_action(gh_mut, action)

    if args.fail_on_red and signal.level is _ph.SignalLevel.RED:
        return 2
    return 0


# stringly: edge
def _signal_level_wire(level: _ph.SignalLevel) -> str:
    return level.value


# stringly: edge
def _action_kind_wire(kind: WatchdogActionKind) -> str:
    return kind.value


def _run_canary() -> int:
    raw_rows = tuple(
        _plan.RawMatrixRow(
            name=row.name,
            runner=row.runner,
            target=row.target,
            setup_target=row.setup_target,
            binary=row.binary,
        )
        for row in _comp.build_matrix()
    )
    plan = _plan.compute_plan(
        _plan.ReleasePlanInput(
            dry_run=True,
            should_release=True,
            should_publish_github_release=False,
            should_publish_pypi=False,
            should_publish_npm=False,
            github_release_immutable=False,
            promote_run_id="",
            npm_release_ref="",
            ref="refs/heads/main",
            macos_arm64_runner=_plan.DEFAULT_MACOS_ARM64_RUNNER,
        )
    )
    enriched = _plan.enrich_build_matrix(
        raw_rows, should_sign_windows=plan.should_sign_windows
    )
    execution_failures = tuple(_comp.release_execution_failures())
    result = evaluate_canary(
        CanaryCheckInput(
            plan=plan,
            raw_target_count=len(raw_rows),
            enriched_matrix=enriched,
            execution_failures=execution_failures,
            dell_concurrency=_plan.compute_build_concurrency(
                _plan.BuildConcurrencyInput(forge_ci=True)
            ),
            hosted_concurrency=_plan.compute_build_concurrency(
                _plan.BuildConcurrencyInput(forge_ci=False)
            ),
        )
    )
    print(result.summary)
    for err in result.failures:
        print(f"  - {err}", file=sys.stderr)
    return 0 if result.ok else 1


def main(
    argv: Sequence[str] | None = None,
    *,
    runner: _ph.CommandRunner = _ph.default_runner,
    clock: _ph.Clock = _ph.default_clock,
) -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    sub = parser.add_subparsers(dest="command", required=True)

    p_watch = sub.add_parser("watchdog", help="evaluate CB-6 and reconcile alert issue")
    p_watch.add_argument("--repo", default=_ph.DEFAULT_REPO)
    p_watch.add_argument("--lease-file", type=Path, default=_lease.DEFAULT_LEASE_PATH)
    p_watch.add_argument("--timeout", type=float, default=_ph.DEFAULT_TIMEOUT_SECS)
    p_watch.add_argument("--dry-run", action="store_true")
    p_watch.add_argument("--fail-on-red", action="store_true")
    p_watch.add_argument("--schedule", default="")
    p_watch.add_argument("--run-canary", default="")
    p_watch.add_argument("--github-output", default="")

    sub.add_parser("canary", help="run weekly dry-run release-planner canary check")

    args = _parse_cli_args(parser, list(argv) if argv is not None else None)
    match args:
        case _WatchdogArgs():
            return asyncio.run(_run_watchdog_async(args, runner=runner, clock=clock))
        case _CanaryArgs():
            return _run_canary()
        case _:
            _assert_never(args)


if __name__ == "__main__":
    raise SystemExit(main())
