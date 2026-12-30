#!/usr/bin/env python3
"""Publish assembled benchmark-stats directory to the `benchmark-stats` branch.

Replaces ``bench/publish_benchmark_stats.sh`` (soldr#5719, soldr#5511) using
``ci._tools.AsyncGitClient``. Bounds history to a rolling 50 commits via
``--depth=49`` shallow clone + commit + force-push.

Security invariant: ``GH_TOKEN`` is NEVER interpolated into any Git CLI URL,
command argv, or ``.git/config``. Authentication is passed exclusively through
an ephemeral ``0o600`` ``GIT_CONFIG_GLOBAL`` file containing an HTTP
``extraHeader``, deleted automatically on exit.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import asyncio
import base64
import os
import shutil
import sys
import tempfile
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import NamedTuple

_REPO_ROOT = Path(__file__).resolve().parents[1]
for _p in (_REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncCommandTransport,
    AsyncGitClient,
    AsyncGitError,
    AsyncGitOptions,
    CancellationToken,
    GitConfigKey,
    OptionalLocks,
    ProbeDeadline,
    RefSpec,
    RemoteName,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

BENCHMARK_BRANCH = "benchmark-stats"
BOT_NAME = "github-actions[bot]"
BOT_EMAIL = "41898282+github-actions[bot]@users.noreply.github.com"
ROLLING_CLONE_DEPTH = 49


class PublishOutcome(Enum):
    """Result classification for one benchmark-stats publication run."""

    PUSHED = "pushed"
    NO_CHANGES = "no-changes"


class CloneMode(Enum):
    """How the temporary publish workspace was populated."""

    SHALLOW = "shallow"
    FULL = "full"
    FRESH_INIT = "fresh-init"


@dataclass(frozen=True)
class PublishReport:
    """Structured report returned by ``publish_benchmark_stats``."""

    outcome: PublishOutcome
    clone_mode: CloneMode
    remote_url: str


def clean_remote_url(repo_full: str) -> str:
    """Return a credential-free HTTPS remote URL for ``owner/repo``."""
    slug = repo_full.strip()
    if "/" not in slug or "@" in slug or any(ch.isspace() for ch in slug):
        raise ValueError(f"invalid repository slug: {repo_full!r}")
    return f"https://github.com/{slug}.git"


def write_ephemeral_auth_config(directory: Path, token: str) -> Path:
    """Write a ``0o600`` temporary Git config carrying Basic auth extraHeader."""
    if not token:
        raise ValueError("GH_TOKEN must be non-empty")
    encoded = base64.b64encode(f"x-access-token:{token}".encode("utf-8")).decode(
        "ascii"
    )
    cfg_path = directory / "git-auth.gitconfig"
    fd = os.open(cfg_path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        content = (
            '[http "https://github.com/"]\n'
            f"\textraHeader = AUTHORIZATION: basic {encoded}\n"
        )
        os.write(fd, content.encode("utf-8"))
    finally:
        os.close(fd)
    return cfg_path


def _overlay_directory(source_dir: Path, publish_dir: Path) -> None:
    for child in list(publish_dir.iterdir()):
        if child.name == ".git":
            continue
        if child.is_dir() and not child.is_symlink():
            shutil.rmtree(child)
        else:
            child.unlink()
    for item in source_dir.iterdir():
        dest = publish_dir / item.name
        if item.is_dir() and not item.is_symlink():
            shutil.copytree(item, dest, symlinks=True)
        else:
            shutil.copy2(item, dest, follow_symlinks=False)


async def publish_benchmark_stats(
    *,
    source_dir: Path,
    repo_full: str,
    git_sha: str,
    gh_token: str,
    cancellation: CancellationToken | None = None,
    transport: AsyncCommandTransport | None = None,
) -> PublishReport:
    """Clone/init ``benchmark-stats``, overlay ``source_dir``, commit, and force-push."""
    if not source_dir.is_dir():
        raise SystemExit(
            f"publish: {source_dir} not found; did assemble_benchmark_stats.sh complete?"
        )
    if not git_sha.strip():
        raise ValueError("git_sha must be non-empty")

    remote_url = clean_remote_url(repo_full)
    branch_ref = RefSpec(BENCHMARK_BRANCH)
    origin = RemoteName("origin")

    with (
        tempfile.TemporaryDirectory(prefix="soldr-bench-auth-") as auth_tmp,
        tempfile.TemporaryDirectory(prefix="soldr-bench-pub-") as pub_tmp,
    ):
        os.chmod(auth_tmp, 0o700)
        auth_cfg = write_ephemeral_auth_config(Path(auth_tmp), gh_token)
        publish_dir = Path(pub_tmp) / "repo"

        cloner = AsyncGitClient(
            Path(pub_tmp),
            AsyncGitOptions(
                locks=OptionalLocks.GIT_DEFAULT,
                deadline=ProbeDeadline.REMOTE,
                cancellation=cancellation,
            ),
            transport=transport,
        )

        clone_mode = CloneMode.FRESH_INIT
        try:
            await cloner.clone(
                remote_url,
                publish_dir,
                branch=branch_ref,
                depth=ROLLING_CLONE_DEPTH,
                git_config_global=auth_cfg,
            )
            clone_mode = CloneMode.SHALLOW
            print(
                "publish: shallow-cloned existing benchmark-stats branch",
                file=sys.stderr,
            )
        except AsyncGitError:
            if publish_dir.exists():
                shutil.rmtree(publish_dir)
            try:
                await cloner.clone(
                    remote_url,
                    publish_dir,
                    branch=branch_ref,
                    git_config_global=auth_cfg,
                )
                clone_mode = CloneMode.FULL
                print(
                    "publish: cloned existing benchmark-stats branch (full)",
                    file=sys.stderr,
                )
            except AsyncGitError:
                if publish_dir.exists():
                    shutil.rmtree(publish_dir)
                publish_dir.mkdir(parents=True, exist_ok=True)
                print(
                    "publish: benchmark-stats branch not present yet; initializing fresh",
                    file=sys.stderr,
                )

        repo_git = AsyncGitClient(
            publish_dir,
            AsyncGitOptions(
                locks=OptionalLocks.GIT_DEFAULT,
                deadline=ProbeDeadline.REMOTE,
                cancellation=cancellation,
            ),
            transport=transport,
        )

        if clone_mode is CloneMode.FRESH_INIT:
            await repo_git.init_repo()
            await repo_git.checkout_branch(branch_ref, force_create=False)

        _overlay_directory(source_dir, publish_dir)

        await repo_git.set_local_config(GitConfigKey.USER_NAME, BOT_NAME)
        await repo_git.set_local_config(GitConfigKey.USER_EMAIL, BOT_EMAIL)
        await repo_git.stage_all()

        if not await repo_git.has_staged_changes():
            print(
                "publish: no content changes vs. existing tip; skipping commit",
                file=sys.stderr,
            )
            return PublishReport(
                outcome=PublishOutcome.NO_CHANGES,
                clone_mode=clone_mode,
                remote_url=remote_url,
            )

        await repo_git.create_commit(f"chore: publish benchmark stats for {git_sha}")

        if await repo_git.remote_get_url(origin) is None:
            await repo_git.remote_add(origin, remote_url)

        await repo_git.push_branch(
            origin,
            branch_ref,
            force=True,
            git_config_global=auth_cfg,
        )
        print("publish: pushed benchmark-stats", file=sys.stderr)
        return PublishReport(
            outcome=PublishOutcome.PUSHED,
            clone_mode=clone_mode,
            remote_url=remote_url,
        )


class CliArgs(NamedTuple):
    repo_full: str
    git_sha: str
    source_dir: Path


def parse_cli(argv: list[str] | None = None) -> CliArgs:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--repo-full",
        default=_env.get(EnvKey.GITHUB_REPOSITORY, ""),
        help="GitHub owner/repo slug (defaults to GITHUB_REPOSITORY).",
    )
    parser.add_argument(
        "--git-sha",
        default=_env.get(EnvKey.GITHUB_SHA, ""),
        help="Commit SHA being recorded (defaults to GITHUB_SHA).",
    )
    parser.add_argument(
        "--source-dir",
        type=Path,
        default=_REPO_ROOT / "benchmark-stats",
        help="Assembled benchmark-stats directory.",
    )
    raw = parser.parse_args(argv)
    return CliArgs(
        repo_full=raw.repo_full,
        git_sha=raw.git_sha,
        source_dir=raw.source_dir,
    )


def main(argv: list[str] | None = None) -> int:
    args = parse_cli(argv)

    gh_token = _env.get(EnvKey.GH_TOKEN, "")
    if not gh_token:
        raise SystemExit("publish_benchmark_stats.py: GH_TOKEN is required")
    if not args.repo_full:
        raise SystemExit("publish_benchmark_stats.py: --repo-full is required")
    if not args.git_sha:
        raise SystemExit("publish_benchmark_stats.py: --git-sha is required")

    asyncio.run(
        publish_benchmark_stats(
            source_dir=args.source_dir,
            repo_full=args.repo_full,
            git_sha=args.git_sha,
            gh_token=gh_token,
        )
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
