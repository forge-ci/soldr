#!/usr/bin/env python3
"""Purge GitHub Actions cache entries whose key contains a given substring.

Replaces the ad-hoc bash ``gh api`` cache-purge loop in
``.github/workflows/perf-cold-warm.yml`` with a typed async helper backed by
``ci._tools.AsyncGitHubReadClient`` and ``ci._tools.AsyncGitHubMutationClient``
(soldr#5719, soldr#5511).
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import asyncio
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import NamedTuple

STDLIB_PYTHON_FLOOR = (3, 11)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"purge_actions_caches.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (_REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncCommandTransport,
    AsyncGhOptions,
    AsyncGitHubMutationClient,
    AsyncGitHubReadClient,
    CacheEntryRecord,
    CacheId,
    CancellationToken,
    RepoSlug,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position


@dataclass(frozen=True)
class PurgeSummary:
    """Outcome summary for one cache-purge run."""

    matched: tuple[CacheEntryRecord, ...]
    deleted: tuple[CacheEntryRecord, ...]
    failed_ids: tuple[str, ...]

    @property
    def unique_keys(self) -> int:
        return len({entry.key for entry in self.matched})


def format_summary_markdown(deleted: tuple[CacheEntryRecord, ...]) -> str:
    """Render a Markdown table of deleted Actions caches for GITHUB_STEP_SUMMARY."""
    lines = [
        "### Purged demo caches",
        "",
        "| Cache ID | Ref | Key |",
        "| --- | --- | --- |",
    ]
    for entry in deleted:
        lines.append(f"| {entry.cache_id} | `{entry.ref}` | `{entry.key}` |")
    return "\n".join(lines) + "\n"


async def purge_matching_caches(
    repo: RepoSlug,
    *,
    key_contains: str,
    summary_path: Path | None = None,
    limit: int = 1000,
    cancellation: CancellationToken | None = None,
    transport: AsyncCommandTransport | None = None,
) -> PurgeSummary:
    """List repo Actions caches and delete every entry whose key contains ``key_contains``."""
    if not key_contains:
        raise ValueError("key_contains must be non-empty")

    options = AsyncGhOptions(repo=repo, cancellation=cancellation)
    reader = AsyncGitHubReadClient(options, transport=transport)
    mutator = AsyncGitHubMutationClient(options, transport=transport)

    all_entries = await reader.list_caches(limit=limit)
    matched = tuple(
        sorted(
            (entry for entry in all_entries if key_contains in entry.key),
            key=lambda entry: (entry.key, entry.cache_id),
        )
    )
    if not matched:
        return PurgeSummary(matched=(), deleted=(), failed_ids=())

    deleted: list[CacheEntryRecord] = []
    failed_ids: list[str] = []
    for entry in matched:
        print(f"Deleting cache {entry.cache_id} (ref={entry.ref}): {entry.key}")
        outcome = await mutator.delete_cache(CacheId(entry.cache_id))
        if outcome.ok:
            deleted.append(entry)
        else:
            failed_ids.append(entry.cache_id)

    deleted_tuple = tuple(deleted)
    if summary_path is not None and deleted_tuple:
        summary_path.parent.mkdir(parents=True, exist_ok=True)
        with summary_path.open("a", encoding="utf-8") as handle:
            handle.write(format_summary_markdown(deleted_tuple))

    return PurgeSummary(
        matched=matched,
        deleted=deleted_tuple,
        failed_ids=tuple(failed_ids),
    )


class _CliArgs(NamedTuple):
    key_contains: str
    repo: str
    summary_path: str
    limit: int


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _CliArgs:
    raw = parser.parse_args(argv)
    if (
        not isinstance(raw.key_contains, str)
        or not isinstance(raw.repo, str)
        or not isinstance(raw.summary_path, str)
        or not isinstance(raw.limit, int)
    ):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(
        key_contains=raw.key_contains,
        repo=raw.repo,
        summary_path=raw.summary_path,
        limit=raw.limit,
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--key-contains",
        required=True,
        help="Delete every Actions cache entry whose key contains this substring.",
    )
    parser.add_argument(
        "--repo",
        default=_env.get(EnvKey.GITHUB_REPOSITORY, ""),
        help="GitHub owner/repo slug (defaults to GITHUB_REPOSITORY).",
    )
    parser.add_argument(
        "--summary-path",
        default=_env.get(EnvKey.GITHUB_STEP_SUMMARY, ""),
        help="Optional Markdown summary file (defaults to GITHUB_STEP_SUMMARY).",
    )
    parser.add_argument("--limit", type=int, default=1000)
    args = _parse_cli_args(parser, argv)

    if not args.repo:
        raise SystemExit(
            "purge_actions_caches.py: --repo or GITHUB_REPOSITORY required"
        )
    summary_path = Path(args.summary_path) if args.summary_path else None
    result = asyncio.run(
        purge_matching_caches(
            RepoSlug.parse(args.repo),
            key_contains=args.key_contains,
            summary_path=summary_path,
            limit=args.limit,
        )
    )
    if not result.matched:
        print(f"No {args.key_contains} caches found (clean slate).")
        return 0
    print(
        f"Deleted {len(result.deleted)} cache entries "
        f"across {result.unique_keys} unique keys."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
