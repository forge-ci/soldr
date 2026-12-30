#!/usr/bin/env python3
"""Reclaim tmpfs and batch-prefetch missing Rust blobs for CI proof verification.

Replaces the inline low-memory ``git config`` / ``git ls-tree`` /
``git cat-file --batch-check`` / ``git fetch --stdin`` shell pipeline and
``$(git rev-parse HEAD)`` in ``.github/workflows/ci.yml`` (soldr#5609,
soldr#5719, soldr#5511).
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import asyncio
import shutil
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import NamedTuple

STDLIB_PYTHON_FLOOR = (3, 11)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"prefetch_proof_blobs.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (_REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncCommandTransport,
    AsyncGitClient,
    AsyncGitError,
    AsyncGitOptions,
    CancellationToken,
    CommitId,
    GitConfigKey,
    OptionalLocks,
    ProbeDeadline,
    RefSpec,
    RemoteName,
    Revision,
)


@dataclass(frozen=True)
class GitConfigSetting:
    """One low-memory repository-local Git configuration entry."""

    key: GitConfigKey
    value: str


LOW_MEMORY_GIT_CONFIG: tuple[GitConfigSetting, ...] = (
    GitConfigSetting(GitConfigKey.CORE_PACKED_GIT_WINDOW_SIZE, "1m"),
    GitConfigSetting(GitConfigKey.CORE_PACKED_GIT_LIMIT, "4m"),
    GitConfigSetting(GitConfigKey.PACK_WINDOW_MEMORY, "1m"),
    GitConfigSetting(GitConfigKey.CORE_DELTA_BASE_CACHE_LIMIT, "1m"),
    GitConfigSetting(GitConfigKey.GREP_THREADS, "1"),
    GitConfigSetting(GitConfigKey.GC_AUTO, "0"),
    GitConfigSetting(GitConfigKey.MAINTENANCE_AUTO, "false"),
)


@dataclass(frozen=True)
class PrefetchReport:
    """Summary of one proof-blob prefetch run."""

    reclaimed_dir: Path | None
    candidate_rust_blobs: int
    missing_blobs: int
    fetched: bool


async def prepare_pr_history(repo: Path, base_sha: str, head_sha: str) -> None:
    """Recover the real comparison graph before diff-scoped PR admission.

    Shallow boundaries can hide a better merge base. Only keep a bounded
    graph if the exact event base is provably an ancestor of both tips.
    Fetch the protected ref from origin, never infer it from a PR commit.
    """
    git = AsyncGitClient(
        repo,
        AsyncGitOptions(locks=OptionalLocks.GIT_DEFAULT, deadline=ProbeDeadline.REMOTE),
    )
    base = Revision(CommitId(base_sha).value)
    head = Revision(CommitId(head_sha).value)
    remote = RemoteName("origin")
    main = RefSpec("+refs/heads/main:refs/remotes/origin/main")
    await git.fetch_ref(remote, main, depth=12, filter_blob_none=True)
    try:
        if await git.is_ancestor(base, head) and await git.is_ancestor(
            base, Revision("refs/remotes/origin/main")
        ):
            return
    except AsyncGitError:
        # The reviewed base may already be outside the shallow main window.
        pass
    # Git protocol's infinite depth. Follow both tips to include branches
    # behind main as well as long linear stacks and update-branch merges.
    for ref in (main, RefSpec(head.value)):
        await git.fetch_ref(remote, ref, depth=2_147_483_647, filter_blob_none=True)
    await git.merge_base(base, head)


async def resolve_head_sha(
    repo_root: Path,
    *,
    cancellation: CancellationToken | None = None,
    transport: AsyncCommandTransport | None = None,
) -> CommitId:
    """Resolve ``HEAD`` to a validated ``CommitId`` via ``AsyncGitClient``."""
    client = AsyncGitClient(
        repo_root,
        AsyncGitOptions(
            locks=OptionalLocks.DISABLED,
            deadline=ProbeDeadline.FAST,
            cancellation=cancellation,
        ),
        transport=transport,
    )
    return await client.resolve_commit(Revision("HEAD"))


_PROOF_WORKFLOW_PREFIX = ".github/workflows/"
_PROOF_EXACT_PATHS: frozenset[str] = frozenset(
    {"Cargo.toml", "local-gate.toml", "ci-attestations.yml"}
)


def _is_proof_blob_path(path: str) -> bool:
    return (
        path.endswith(".rs")
        or path.startswith(_PROOF_WORKFLOW_PREFIX)
        or path in _PROOF_EXACT_PATHS
    )


async def prefetch_rust_proof_blobs(
    repo_root: Path,
    *,
    base_sha: str,
    head_sha: str,
    reclaim_dir: Path | None = None,
    remote: str = "origin",
    cancellation: CancellationToken | None = None,
    transport: AsyncCommandTransport | None = None,
) -> PrefetchReport:
    """Reclaim ``reclaim_dir``, apply low-memory git limits, and prefetch missing proof blobs."""
    reclaimed: Path | None = None
    if reclaim_dir is not None:
        target = reclaim_dir if reclaim_dir.is_absolute() else repo_root / reclaim_dir
        if target.exists():
            shutil.rmtree(target)
            reclaimed = target

    client = AsyncGitClient(
        repo_root,
        AsyncGitOptions(
            locks=OptionalLocks.GIT_DEFAULT,
            deadline=ProbeDeadline.REMOTE,
            cancellation=cancellation,
        ),
        transport=transport,
    )

    for setting in LOW_MEMORY_GIT_CONFIG:
        await client.set_local_config(setting.key, setting.value)

    base_entries = (
        await client.ls_tree_blobs(Revision(CommitId(base_sha).value))
        if base_sha.strip()
        else ()
    )
    head_commit = CommitId(head_sha)
    head_entries = await client.ls_tree_blobs(Revision(head_commit.value))

    proof_oids_by_value: dict[str, CommitId] = {}
    for entry in (*base_entries, *head_entries):
        if _is_proof_blob_path(entry.path):
            proof_oids_by_value[entry.blob_sha.value] = entry.blob_sha
    unique_oids = tuple(proof_oids_by_value[key] for key in sorted(proof_oids_by_value))

    missing = await client.find_missing_objects(unique_oids, no_lazy_fetch=True)
    fetched = False
    if missing:
        await client.fetch_oids_stdin(RemoteName(remote), missing)
        fetched = True

    return PrefetchReport(
        reclaimed_dir=reclaimed,
        candidate_rust_blobs=len(unique_oids),
        missing_blobs=len(missing),
        fetched=fetched,
    )


class _HeadArgs(NamedTuple):
    repo_root: Path


class _PrHistoryArgs(NamedTuple):
    repo_root: Path
    base_sha: str
    head_sha: str


class _PrefetchArgs(NamedTuple):
    repo_root: Path
    base_sha: str
    head_sha: str
    reclaim_dir: Path | None
    remote: str


def parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _HeadArgs | _PrHistoryArgs | _PrefetchArgs:
    raw = parser.parse_args(argv)
    if raw.command == "resolve-head":
        return _HeadArgs(repo_root=raw.repo_root)
    if raw.command == "prepare-pr":
        return _PrHistoryArgs(raw.repo_root, raw.base_sha, raw.head_sha)
    if raw.command == "prefetch":
        return _PrefetchArgs(
            repo_root=raw.repo_root,
            base_sha=raw.base_sha,
            head_sha=raw.head_sha,
            reclaim_dir=raw.reclaim_dir,
            remote=raw.remote,
        )
    return parser.error("unknown subcommand")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)

    head_parser = subparsers.add_parser(
        "resolve-head", help="Resolve HEAD commit OID via AsyncGitClient."
    )
    head_parser.add_argument("--repo-root", type=Path, default=Path.cwd())

    history_parser = subparsers.add_parser(
        "prepare-pr",
        help="Validate shallow PR history before diff-scoped policy checks.",
    )
    history_parser.add_argument("--repo-root", type=Path, default=Path.cwd())
    history_parser.add_argument("--base-sha", required=True)
    history_parser.add_argument("--head-sha", required=True)

    prefetch_parser = subparsers.add_parser(
        "prefetch",
        help="Reclaim tmpfs, configure low-memory git, and prefetch missing *.rs blobs.",
    )
    prefetch_parser.add_argument("--repo-root", type=Path, default=Path.cwd())
    prefetch_parser.add_argument("--base-sha", required=True)
    prefetch_parser.add_argument("--head-sha", required=True)
    prefetch_parser.add_argument("--reclaim-dir", type=Path, default=None)
    prefetch_parser.add_argument("--remote", default="origin")

    args = parse_cli_args(parser, argv)
    if isinstance(args, _HeadArgs):
        commit = asyncio.run(resolve_head_sha(args.repo_root))
        print(commit.value)
        return 0
    if isinstance(args, _PrHistoryArgs):
        if (args.repo_root / ".git" / "shallow").is_file():
            asyncio.run(
                prepare_pr_history(args.repo_root, args.base_sha, args.head_sha)
            )
        return 0
    report = asyncio.run(
        prefetch_rust_proof_blobs(
            args.repo_root,
            base_sha=args.base_sha,
            head_sha=args.head_sha,
            reclaim_dir=args.reclaim_dir,
            remote=args.remote,
        )
    )
    print(
        f"prefetch_proof_blobs: candidates={report.candidate_rust_blobs} "
        f"missing={report.missing_blobs} fetched={report.fetched}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
