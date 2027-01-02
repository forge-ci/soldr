#!/usr/bin/env python3
"""Verify a published GitHub Release has every contract-required asset.

This is the release-side GitHub asset gate extracted from auto-release.yml
(soldr#2469 step 2.2). The data validation is deliberately pure so the
workflow's release-state decisions can be exercised from fixtures.
"""

from __future__ import annotations

import argparse
import asyncio
import importlib.util
import json
import subprocess
import sys
from pathlib import Path
from typing import Any, NamedTuple, Protocol, TypedDict, cast

# Use typed ci/_tools client without an installed Python dependency.
_ROOT = Path(__file__).resolve().parents[2]
for _p in (_ROOT / "src", _ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncGhOptions,
    AsyncGitHubError,
    AsyncGitHubReadClient,
    ReleaseJsonField,
    RepoSlug,
    TagName,
)

from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

STDLIB_PYTHON_FLOOR = (3, 11)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"verify_github_release_assets.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )


def load_release_completeness() -> Any:
    """Load the sibling helper in direct-exec and file-loaded test modes."""
    path = Path(__file__).with_name("release_completeness.py")
    spec = importlib.util.spec_from_file_location("release_completeness", path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"could not load release completeness helper: {path}")
    module = importlib.util.module_from_spec(spec)
    # Registered before exec so the helper's @dataclass classes can resolve
    # their own module namespace when this script runs as a file.
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return cast(Any, module)


RELEASE_COMPLETENESS = load_release_completeness()


def verify_release_assets(
    tag: str, release: ReleaseData, *, draft: bool = False
) -> list[str]:
    """Return named failures for an incomplete GitHub Release.

    By default the release must be published. With `draft`, it must still be
    a draft: the publish job checks the full asset set there, before it makes
    the release public (soldr#2469 4.2), because a published immutable release
    can no longer gain assets.
    """
    failures: list[str] = []
    if draft and release.get("isDraft") is not True:
        failures.append(f"GitHub release {tag} is not a draft")
    if not draft and release.get("isDraft") is not False:
        failures.append(f"GitHub release {tag} is still a draft")

    assets = {
        asset.get("name"): asset.get("size")
        for asset in release.get("assets", [])
        if isinstance(asset, dict)
    }
    for name in RELEASE_COMPLETENESS.expected_github_assets(
        tag, RELEASE_COMPLETENESS.included_triples()
    ):
        size = assets.get(name)
        if size is None:
            failures.append(f"GitHub release {tag} is missing expected asset: {name}")
        elif not isinstance(size, int) or size <= 0:
            failures.append(f"GitHub release asset {name} has invalid size {size!r}")
    return failures


class ReleaseAsset(TypedDict):
    name: str
    size: int


class ReleaseData(TypedDict):
    isDraft: bool
    assets: list[ReleaseAsset]


async def fetch_release(tag: str, repo: str) -> ReleaseData:
    """Read release metadata through the typed async GitHub CLI client."""
    client = AsyncGitHubReadClient(AsyncGhOptions(repo=RepoSlug.parse(repo)))
    view = await client.view_release(
        TagName(tag),
        json_fields=(ReleaseJsonField.ASSETS, ReleaseJsonField.IS_DRAFT),
    )
    return {
        "isDraft": view.is_draft,
        "assets": [{"name": item.name, "size": item.size} for item in view.assets],
    }


class _CliArgs(NamedTuple):
    version: str
    repo: str
    draft: bool


def parse_cli_args(parser: argparse.ArgumentParser, argv: list[str] | None) -> _CliArgs:
    raw = parser.parse_args(argv)
    return _CliArgs(version=raw.version, repo=raw.repo, draft=raw.draft)


class FetchRelease(Protocol):
    """`fetch_release`: one release's draft flag and assets, by tag."""

    async def __call__(self, tag: str, repo: str, /) -> ReleaseData: ...


def main(argv: list[str] | None = None, *, fetch: FetchRelease = fetch_release) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--version", required=True, help="release tag, e.g. v0.9.1")
    parser.add_argument(
        "--repo",
        default=_env.get(EnvKey.GITHUB_REPOSITORY, "forge-ci/soldr"),
        help="GitHub owner/repository (defaults to GITHUB_REPOSITORY)",
    )
    parser.add_argument(
        "--draft",
        action="store_true",
        help="verify the still-draft release before it is published (soldr#2469 4.2)",
    )
    args = parse_cli_args(parser, argv)
    tag = args.version if args.version.startswith("v") else f"v{args.version}"
    try:
        failures = verify_release_assets(
            tag, asyncio.run(fetch(tag, args.repo)), draft=args.draft
        )
    except (
        subprocess.CalledProcessError,
        json.JSONDecodeError,
        AsyncGitHubError,
        ValueError,
    ) as error:
        print(f"could not inspect GitHub release {tag}: {error}", file=sys.stderr)
        return 1
    if failures:
        print("\n".join(failures), file=sys.stderr)
        return 1
    print(
        f"GitHub release {tag} has "
        f"{len(RELEASE_COMPLETENESS.expected_github_assets(tag, RELEASE_COMPLETENESS.included_triples()))} expected assets."
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
