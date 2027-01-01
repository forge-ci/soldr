#!/usr/bin/env python3
"""Validate an immutable release before an npm-only recovery publish."""

from __future__ import annotations

import argparse
import asyncio
import importlib.util
import json
import re
import sys
import urllib.parse
from collections.abc import Awaitable, Callable, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import NamedTuple, TypeAlias, cast

# Use typed Git client without an installed Python dependency.
_BOOT_ROOT = Path(__file__).resolve().parents[2]
for _p in (Path(__file__).resolve().parent, _BOOT_ROOT / "src", _BOOT_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncGitClient,
    AsyncGitError,
    AsyncGitOptions,
    OptionalLocks,
    Revision,
)
from network_client import (  # noqa: E402  # pylint: disable=wrong-import-position
    HttpClient,
    HttpHeaders,
    HttpRequest,
    parse_json_body,
)

from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

_completeness_path = Path(__file__).resolve().with_name("release_completeness.py")
_completeness_spec = importlib.util.spec_from_file_location(
    "release_completeness", _completeness_path
)
if _completeness_spec is None or _completeness_spec.loader is None:
    raise ImportError(f"cannot load {_completeness_path}")
_completeness = importlib.util.module_from_spec(_completeness_spec)
# Registered before exec so the helper's @dataclass classes can resolve their
# own module namespace when this script runs as a file.
sys.modules[_completeness_spec.name] = _completeness
_completeness_spec.loader.exec_module(_completeness)

# soldr#2763: the npm recovery lane pins Python 3.13, but this script is also
# run by hand during an incident, where the interpreter is whatever the operator
# has. Fail with an actionable message instead of an ImportError traceback.
try:
    import tomllib as _toml  # 3.11+
except ImportError:  # pragma: no cover -- older Pythons
    try:
        import tomli as _toml  # type: ignore[import,no-redef]
    except ImportError:
        sys.stderr.write(
            "validate_npm_release_recovery.py: needs Python 3.11+ (tomllib) "
            "or `pip install tomli`\n"
        )
        sys.exit(2)


HTTP = HttpClient()


class ValidationError(RuntimeError):
    """The requested npm recovery is not tied to a complete release."""


# Raw GitHub/PyPI documents are serialization boundaries, not internal records.
JsonValue: TypeAlias = (
    str | int | float | bool | None | list["JsonValue"] | dict[str, "JsonValue"]
)
JsonObject = dict[str, JsonValue]
JsonFetcher = Callable[[str, str | None], JsonObject]
GitRunner = Callable[[Path, Sequence[str]], Awaitable[str] | str]


def fetch_json(
    url: str, token: str | None = None, *, http: HttpClient = HTTP
) -> JsonObject:
    headers = HttpHeaders({"Accept": "application/vnd.github+json"})
    if token:
        headers["Authorization"] = f"Bearer {token}"
        headers["X-GitHub-Api-Version"] = "2022-11-28"
    response = http.fetch(HttpRequest(url, headers=headers))
    payload = parse_json_body(response.body).value
    if not isinstance(payload, dict):
        raise ValidationError(f"expected a JSON object from {url}")
    return cast(JsonObject, payload)


# stringly: edge
async def git_output(source_dir: Path, arguments: Sequence[str]) -> str:
    tokens = list(arguments)
    if len(tokens) == 2 and tokens[0] == "rev-parse":
        try:
            return await AsyncGitClient(
                source_dir, AsyncGitOptions(locks=OptionalLocks.GIT_DEFAULT)
            ).rev_parse(Revision(tokens[1]))
        except (AsyncGitError, ValueError) as exc:
            raise ValidationError(f"git {' '.join(tokens)} failed: {exc}") from exc
    if len(tokens) == 3 and tokens[0] == "rev-parse" and tokens[1] == "--verify":
        try:
            return await AsyncGitClient(
                source_dir, AsyncGitOptions(locks=OptionalLocks.GIT_DEFAULT)
            ).rev_parse_verify(Revision(tokens[2]))
        except (AsyncGitError, ValueError) as exc:
            raise ValidationError(f"git {' '.join(tokens)} failed: {exc}") from exc
    raise ValidationError(f"unsupported git query: {' '.join(tokens)}")


@dataclass(frozen=True)
class SourceVersions:
    """The three version declarations a release must agree on."""

    npm: str
    cargo: str
    lock: str


# stringly: edge
def _is_soldr_cli_package(item: object) -> bool:
    return isinstance(item, dict) and item.get("name") == "soldr-cli"


# stringly: edge
def _is_bdist_wheel_item(item: object) -> bool:
    return isinstance(item, dict) and item.get("packagetype") == "bdist_wheel"


def _versions(source_dir: Path) -> SourceVersions:
    package = json.loads((source_dir / "package.json").read_text(encoding="utf-8"))
    with (source_dir / "Cargo.toml").open("rb") as stream:
        cargo = _toml.load(stream)
    with (source_dir / "Cargo.lock").open("rb") as stream:
        lock = _toml.load(stream)

    npm_version = package["version"]
    cargo_version = cargo["workspace"]["package"]["version"]
    cli_versions = [
        item["version"] for item in lock["package"] if _is_soldr_cli_package(item)
    ]
    if len(cli_versions) != 1:
        raise ValidationError("Cargo.lock must contain exactly one soldr-cli package")
    return SourceVersions(npm_version, cargo_version, cli_versions[0])


async def _resolve_git(
    run_git: GitRunner, source_dir: Path, arguments: Sequence[str]
) -> str:
    result = run_git(source_dir, arguments)
    if isinstance(result, Awaitable):
        return await result
    return result


async def validate_recovery(  # noqa: C901
    *,
    repository: str,
    release_ref: str,
    source_dir: Path,
    token: str | None,
    get_json: JsonFetcher = fetch_json,
    run_git: GitRunner = git_output,
) -> str:
    """Return the validated version or raise ``ValidationError``."""
    if not re.fullmatch(
        r"v(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)", release_ref
    ):
        raise ValidationError("npm recovery requires an exact stable vX.Y.Z tag")

    versions = _versions(source_dir)
    npm_version, cargo_version = versions.npm, versions.cargo
    lock_version = versions.lock
    version = release_ref.removeprefix("v")
    if {npm_version, cargo_version, lock_version} != {version}:
        raise ValidationError(
            "release tag, package.json, Cargo.toml, and Cargo.lock versions must match"
        )

    head = await _resolve_git(run_git, source_dir, ["rev-parse", "--verify", "HEAD"])
    tag_commit = await _resolve_git(
        run_git,
        source_dir,
        ["rev-parse", "--verify", f"refs/tags/{release_ref}^{{commit}}"],
    )
    if tag_commit != head:
        raise ValidationError(
            f"{release_ref} resolves to {tag_commit}, not checked-out {head}"
        )

    encoded_ref = urllib.parse.quote(release_ref, safe="")
    release_url = (
        f"https://api.github.com/repos/{repository}/releases/tags/{encoded_ref}"
    )
    release = get_json(release_url, token)
    if release.get("tag_name") != release_ref:
        raise ValidationError("GitHub release tag does not match the requested tag")
    if release.get("draft") is not False:
        raise ValidationError("GitHub release must be published, not draft")
    if release.get("immutable") is not True:
        raise ValidationError("GitHub release must be immutable")
    target = release.get("target_commitish")
    if isinstance(target, str) and re.fullmatch(r"[0-9a-fA-F]{40}", target):
        if target.lower() != head.lower():
            raise ValidationError("GitHub release target does not match the tag commit")

    assets = release.get("assets")
    if not isinstance(assets, list):
        raise ValidationError("GitHub release assets are missing")
    asset_names: set[str] = {
        name
        for asset in assets
        if isinstance(asset, dict) and isinstance((name := asset.get("name")), str)
    }
    triples = _completeness.included_triples(
        source_dir / "ci" / "canonical-targets.json"
    )
    expected_assets = set(_completeness.expected_github_assets(release_ref, triples))
    missing_assets = sorted(expected_assets - asset_names)
    if missing_assets:
        raise ValidationError(
            f"GitHub release missing required assets: {', '.join(missing_assets)}"
        )
    for name in sorted(expected_assets):
        matching = [
            asset
            for asset in assets
            if isinstance(asset, dict) and asset.get("name") == name
        ]
        size = matching[0].get("size") if len(matching) == 1 else None
        if (
            len(matching) != 1
            or not isinstance(size, int)
            or isinstance(size, bool)
            or size <= 0
        ):
            raise ValidationError(f"GitHub release asset {name} has invalid size")
    github_wheels = {
        name
        for name in asset_names
        if isinstance(name, str)
        and name.startswith(f"soldr-{version}-")
        and name.endswith(".whl")
    }
    pypi_url = f"https://pypi.org/pypi/soldr/{version}/json"
    pypi = get_json(pypi_url, None)
    if cast(JsonObject, pypi.get("info", {})).get("version") != version:
        raise ValidationError("PyPI release version does not match the requested tag")
    pypi_wheels: set[str] = {
        filename
        for item in cast(list[JsonValue], pypi.get("urls", []))
        if _is_bdist_wheel_item(item)
        and isinstance(item, dict)
        and isinstance((filename := item.get("filename")), str)
    }
    missing_pypi = sorted(
        set(_completeness.expected_pypi_wheels(release_ref, triples)) - pypi_wheels
    )
    if missing_pypi:
        raise ValidationError(
            f"PyPI missing required wheels: {', '.join(missing_pypi)}"
        )
    if github_wheels != pypi_wheels:
        raise ValidationError("GitHub and PyPI wheel sets do not match")

    return version


class CliArgs(NamedTuple):
    repository: str
    release_ref: str
    source_dir: Path


def parse_cli() -> CliArgs:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repository", required=True)
    parser.add_argument("--release-ref", required=True)
    parser.add_argument("--source-dir", type=Path, default=Path.cwd())
    raw = parser.parse_args()
    return CliArgs(
        repository=raw.repository,
        release_ref=raw.release_ref,
        source_dir=raw.source_dir,
    )


def main() -> int:
    args = parse_cli()

    version = asyncio.run(
        validate_recovery(
            repository=args.repository,
            release_ref=args.release_ref,
            source_dir=args.source_dir.resolve(),
            token=_env.get(EnvKey.GH_TOKEN),
        )
    )
    print(f"validated immutable npm recovery release v{version}")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, KeyError, TypeError, ValidationError, json.JSONDecodeError) as exc:
        raise SystemExit(f"npm release recovery validation failed: {exc}") from exc
