#!/usr/bin/env python3
"""Wait on a pull request's checks, returning on the FIRST failure or when all pass.

`gh pr checks --watch` waits for every check to finish before it returns,
so a lane that fails in minute two still costs the full wall-clock of the
slowest lane. This script polls `gh pr checks --json` through typed
`ci._tools.AsyncGitHubReadClient` / `AsyncGitHubMutationClient` and exits as
soon as the outcome is decided:

* exit 1 -- at least one check is in the `fail` bucket (names + links printed)
* exit 0 -- no check is pending and none failed (pass / skipping only)
* exit 2 -- the deadline passed with checks still pending
* exit 3 -- `gh` itself failed (auth, unknown PR, network)

With `--cancel`, the first failure also cancels every still-running workflow
run for the PR's head commit, so the whole CI fan-out fails fast instead of
burning runner minutes on a result that is already red.

Usage:
    pr_wait_fast.py <pr-number-or-url> [--repo owner/name] [--interval 20]
                    [--timeout 5400] [--cancel]
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import asyncio
import sys
import time
from collections.abc import Sequence
from pathlib import Path

_REPO_ROOT = Path(__file__).resolve().parents[3]
for _bootstrap_dir in (_REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_bootstrap_dir) not in sys.path:
        sys.path.insert(0, str(_bootstrap_dir))

from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncGhOptions,
    AsyncGitHubError,
    AsyncGitHubMutationClient,
    AsyncGitHubReadClient,
    CommitId,
    PrCheckRecord,
    PrSelector,
    RepoSlug,
    RunStatus,
)

Check = PrCheckRecord

FAIL_BUCKETS: frozenset[str] = frozenset({"fail"})
DONE_BUCKETS: frozenset[str] = frozenset({"pass", "skipping"})
INFLIGHT_STATUSES: frozenset[RunStatus] = frozenset(
    {
        RunStatus.QUEUED,
        RunStatus.IN_PROGRESS,
        RunStatus.WAITING,
        RunStatus.PENDING,
    }
)


def _make_options(repo: str | None) -> AsyncGhOptions:
    slug = RepoSlug.parse(repo) if repo else None
    return AsyncGhOptions(repo=slug)


async def fetch_checks(
    pr: str,
    repo: str | None,
    *,
    client: AsyncGitHubReadClient | None = None,
) -> list[Check]:
    gh = client or AsyncGitHubReadClient(_make_options(repo))
    try:
        return list(await gh.pr_checks(PrSelector(pr)))
    except (AsyncGitHubError, ValueError) as exc:
        sys.stderr.write(f"{exc}\n")
        raise SystemExit(3) from exc


async def head_sha(
    pr: str,
    repo: str | None,
    *,
    client: AsyncGitHubReadClient | None = None,
) -> CommitId:
    gh = client or AsyncGitHubReadClient(_make_options(repo))
    try:
        return await gh.pr_head_sha(PrSelector(pr))
    except (AsyncGitHubError, ValueError) as exc:
        sys.stderr.write(f"{exc}\n")
        raise SystemExit(3) from exc


async def cancel_inflight_runs(
    sha: CommitId,
    repo: str | None,
    *,
    read_client: AsyncGitHubReadClient | None = None,
    mutation_client: AsyncGitHubMutationClient | None = None,
) -> list[str]:
    options = _make_options(repo)
    gh_read = read_client or AsyncGitHubReadClient(options)
    gh_mut = mutation_client or AsyncGitHubMutationClient(options)
    try:
        runs = await gh_read.list_commit_runs(sha, limit=100)
    except AsyncGitHubError as exc:
        sys.stderr.write(f"{exc}\n")
        return []
    cancelled: list[str] = []
    for run in runs:
        if run.status in INFLIGHT_STATUSES:
            try:
                outcome = await gh_mut.cancel_run(run.run_id)
            except AsyncGitHubError:
                continue
            if outcome.ok:
                cancelled.append(f"{run.name} (#{run.run_id.value})")
    return cancelled


def summarize(checks: Sequence[Check]) -> str:
    counts: dict[str, int] = {}
    for check in checks:
        counts[check.bucket] = counts.get(check.bucket, 0) + 1
    return ", ".join(f"{k}={v}" for k, v in sorted(counts.items())) or "no checks yet"


async def _handle_failed_checks(
    failed: Sequence[Check],
    args: argparse.Namespace,
    pr_selector: PrSelector,
    gh_read: AsyncGitHubReadClient,
    gh_mut: AsyncGitHubMutationClient,
) -> int:
    print("\nFAILED:")
    for check in failed:
        print(f"  - {check.name}  {check.link}")
    if args.cancel:
        sha = await head_sha(pr_selector.value, args.repo, client=gh_read)
        cancelled = await cancel_inflight_runs(
            sha,
            args.repo,
            read_client=gh_read,
            mutation_client=gh_mut,
        )
        if cancelled:
            print("\nCancelled in-flight runs:")
            for name in cancelled:
                print(f"  - {name}")
    return 1


async def wait_for_pr(
    args: argparse.Namespace,
    *,
    read_client: AsyncGitHubReadClient | None = None,
    mutation_client: AsyncGitHubMutationClient | None = None,
) -> int:
    try:
        options = _make_options(args.repo)
        pr_selector = PrSelector(args.pr)
    except ValueError as exc:
        sys.stderr.write(f"{exc}\n")
        return 3

    gh_read = read_client or AsyncGitHubReadClient(options)
    gh_mut = mutation_client or AsyncGitHubMutationClient(options)

    started = time.monotonic()
    last_summary: str | None = None
    while True:
        checks = await fetch_checks(pr_selector.value, args.repo, client=gh_read)
        summary = summarize(checks)
        if summary != last_summary:
            print(f"[{int(time.monotonic() - started):>5}s] {summary}", flush=True)
            last_summary = summary

        failed = [c for c in checks if c.bucket in FAIL_BUCKETS]
        if failed:
            return await _handle_failed_checks(
                failed, args, pr_selector, gh_read, gh_mut
            )

        elapsed = time.monotonic() - started
        if checks and all(c.bucket in DONE_BUCKETS for c in checks):
            print("\nALL PASSED")
            return 0
        if not checks and elapsed > args.grace:
            print("\nno checks reported for this PR head", file=sys.stderr)
            return 2
        if elapsed > args.timeout:
            pending = [c.name for c in checks if c.bucket not in DONE_BUCKETS]
            print(f"\nTIMEOUT with pending: {', '.join(pending)}", file=sys.stderr)
            return 2
        await asyncio.sleep(args.interval)


def _parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    description = (__doc__ or "").split("\n\n")[0]
    parser = argparse.ArgumentParser(description=description)
    parser.add_argument("pr", help="PR number, branch, or URL (as accepted by gh)")
    parser.add_argument("--repo", help="owner/name; defaults to the current repo")
    parser.add_argument("--interval", type=float, default=20.0, help="poll seconds")
    parser.add_argument(
        "--timeout", type=float, default=5400.0, help="deadline seconds"
    )
    parser.add_argument(
        "--cancel",
        action="store_true",
        help="on first failure, cancel every still-running run for the head commit",
    )
    parser.add_argument(
        "--grace",
        type=float,
        default=90.0,
        help="seconds to keep polling when no checks are reported yet (fresh push)",
    )
    return parser.parse_args(argv)


def main(argv: Sequence[str] | None = None) -> int:
    return asyncio.run(wait_for_pr(_parse_args(argv)))


if __name__ == "__main__":
    raise SystemExit(main())
