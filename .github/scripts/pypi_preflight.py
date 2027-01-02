#!/usr/bin/env python3
"""Preflight the wheel set against PyPI's storage limits before upload (soldr#3343).

PyPI rejects a file over its per-file limit and any upload past the project's
total storage limit, and a rejection mid-way through a publish leaves a
partial release. This check runs first and fails before any byte is sent:

* every wheel must be within the per-file limit (PyPI default 100 MB);
* the project's current total plus the wheels not already on PyPI must be
  within the project limit (PyPI default 10 GB).

PyPI's JSON API reports file sizes but not a project's configured limits, so
the defaults apply unless overridden (``--file-limit-bytes``,
``--project-limit-bytes``) when PyPI has raised them for the project. If the
current total cannot be fetched, the check fails rather than assume headroom.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import json
import sys
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from typing import NamedTuple, cast

_SCRIPTS = str(Path(__file__).resolve().parent)
if _SCRIPTS not in sys.path:
    sys.path.insert(0, _SCRIPTS)  # pyright: ignore[reportSysPathMutation]
from network_client import (  # noqa: E402  # pylint: disable=wrong-import-position
    HttpClient,
    RetryPolicy,
    parse_json_body,
)

STDLIB_PYTHON_FLOOR = (3, 11)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"pypi_preflight.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

PROJECT = "soldr"
HTTP = HttpClient()
# The prepare job has 5 minutes and also runs release_detect.py.
PYPI_POLICY = RetryPolicy(budget_secs=60)


@dataclass(frozen=True)
class StorageLimits:
    file_limit_bytes: int = 100 * 1000 * 1000
    sdist_limit_bytes: int = 20 * 1024 * 1024  # 20 MiB hard budget (soldr#4202)
    project_limit_bytes: int = 10 * 1000 * 1000 * 1000
    min_headroom_bytes: int = 300 * 1000 * 1000
    warn_fraction: float = 0.9


STORAGE = StorageLimits()


PRUNE_SKILL_HINT = (
    "run the `/pypi-prune` skill (`~/.claude/skills/pypi-prune/SKILL.md`) to prune "
    "old releases on PyPI or request a higher project limit first"
)


@dataclass(frozen=True)
class Wheel:
    name: str
    size: int


@dataclass(frozen=True)
class PublishedFile:
    name: str
    size: int


@dataclass(frozen=True)
class Verdict:
    failures: tuple[str, ...]
    warnings: tuple[str, ...]
    new_bytes: int
    projected_bytes: int


@dataclass(frozen=True)
class HeadroomVerdict:
    current_bytes: int
    project_limit: int
    remaining_bytes: int
    min_headroom_bytes: int
    failures: tuple[str, ...]
    warnings: tuple[str, ...]


def local_wheels(dist: Path) -> list[Wheel]:
    """Every PyPI distribution file in `dist` (platform wheels + sdist, soldr#4202)."""
    files = [*dist.glob("*.whl"), *dist.glob("*.tar.gz")]
    return sorted(
        (Wheel(path.name, path.stat().st_size) for path in files),
        key=lambda wheel: wheel.name,
    )


def published_files(document: object) -> list[PublishedFile]:
    """Every file of every release in a PyPI project JSON document."""
    if not isinstance(document, dict):
        raise ValueError("PyPI project JSON is not an object")
    doc = cast(dict[str, object], document)
    releases = doc.get("releases")
    if not isinstance(releases, dict):
        raise ValueError("PyPI project JSON has no releases map")
    files: list[PublishedFile] = []
    for entries in cast(dict[str, object], releases).values():
        if not isinstance(entries, list):
            continue
        for entry in cast(list[object], entries):
            if isinstance(entry, dict):
                row = cast(dict[str, object], entry)
                raw_size = row["size"]
                if not isinstance(raw_size, (int, str)) or isinstance(raw_size, bool):
                    raise ValueError(f"invalid PyPI file size: {raw_size!r}")
                files.append(PublishedFile(str(row["filename"]), int(raw_size)))
    return files


def published_versions(document: object) -> frozenset[str]:
    """Return every PyPI version that has at least one uploaded distribution file."""
    if not isinstance(document, dict):
        raise ValueError("PyPI project JSON is not an object")
    doc = cast(dict[str, object], document)
    releases = doc.get("releases")
    if not isinstance(releases, dict):
        raise ValueError("PyPI project JSON has no releases map")
    versions: set[str] = set()
    for version, entries in cast(dict[str, object], releases).items():
        if isinstance(entries, list) and cast(list[object], entries):
            versions.add(str(version))
    return frozenset(versions)


def check_headroom(
    published: list[PublishedFile],
    *,
    project_limit: int = STORAGE.project_limit_bytes,
    min_headroom_bytes: int = STORAGE.min_headroom_bytes,
) -> HeadroomVerdict:
    """Verify PyPI project storage has at least ``min_headroom_bytes`` free."""
    current = sum(item.size for item in published)
    remaining = project_limit - current
    failures: list[str] = []
    warnings: list[str] = []
    if remaining < min_headroom_bytes:
        failures.append(
            f"PyPI storage headroom is {remaining} bytes "
            f"({remaining / 1_000_000:.1f} MB remaining of {project_limit} bytes; "
            f"currently {current} bytes used), below the required "
            f"{min_headroom_bytes}-byte ({min_headroom_bytes / 1_000_000:.1f} MB) "
            f"headroom floor; {PRUNE_SKILL_HINT}"
        )
    elif current > STORAGE.warn_fraction * project_limit:
        warnings.append(
            f"PyPI project storage is at {current} of {project_limit} bytes "
            f"({current / project_limit:.0%}, {remaining / 1_000_000:.1f} MB free); "
            f"{PRUNE_SKILL_HINT}"
        )
    return HeadroomVerdict(
        current_bytes=current,
        project_limit=project_limit,
        remaining_bytes=remaining,
        min_headroom_bytes=min_headroom_bytes,
        failures=tuple(failures),
        warnings=tuple(warnings),
    )


def evaluate(
    wheels: list[Wheel],
    published: list[PublishedFile],
    *,
    file_limit: int,
    project_limit: int,
) -> Verdict:
    failures: list[str] = []
    warnings: list[str] = []
    if not wheels:
        failures.append("no wheels to publish in the dist directory")
    for wheel in wheels:
        if wheel.size > file_limit:
            failures.append(
                f"{wheel.name} is {wheel.size} bytes, over the {file_limit}-byte "
                "PyPI per-file limit"
            )
        if wheel.name.endswith(".tar.gz") and wheel.size > STORAGE.sdist_limit_bytes:
            failures.append(
                f"{wheel.name} is {wheel.size} bytes, over the {STORAGE.sdist_limit_bytes}-byte "
                "sdist size budget (soldr#4202)"
            )
    already = {item.name for item in published}
    new_bytes = sum(wheel.size for wheel in wheels if wheel.name not in already)
    current = sum(item.size for item in published)
    projected = current + new_bytes
    if projected > project_limit:
        failures.append(
            f"project total would reach {projected} bytes, over the "
            f"{project_limit}-byte PyPI project limit (currently {current}); "
            f"{PRUNE_SKILL_HINT}"
        )
    elif projected > STORAGE.warn_fraction * project_limit:
        warnings.append(
            f"project total will reach {projected} of {project_limit} bytes "
            f"({projected / project_limit:.0%}); request a higher limit soon"
        )
    return Verdict(tuple(failures), tuple(warnings), new_bytes, projected)


def fetch_project(project: str, *, http: HttpClient = HTTP) -> object:
    url = f"https://pypi.org/pypi/{project}/json"
    return parse_json_body(http.fetch(url, policy=PYPI_POLICY).body).value


def probe_project_headroom(
    project: str = PROJECT,
    *,
    project_limit: int = STORAGE.project_limit_bytes,
    min_headroom_bytes: int = STORAGE.min_headroom_bytes,
    fetch: Callable[[str], object] = fetch_project,
) -> HeadroomVerdict:
    """Fetch PyPI project JSON and evaluate storage quota headroom."""
    published = published_files(fetch(project))
    return check_headroom(
        published,
        project_limit=project_limit,
        min_headroom_bytes=min_headroom_bytes,
    )


def _run_headroom_mode(
    project: str,
    *,
    project_limit: int,
    min_headroom: int,
    fetch: Callable[[str], object] = fetch_project,
) -> int:
    if min_headroom < 0:
        print(
            f"::error::--min-headroom-bytes must be non-negative, got {min_headroom}",
            file=sys.stderr,
        )
        return 1
    try:
        published = published_files(fetch(project))
    except (OSError, ValueError, KeyError, json.JSONDecodeError) as error:
        print(
            f"::error::cannot establish the PyPI project's current size ({error}); "
            "refusing to start release without known headroom",
            file=sys.stderr,
        )
        return 1
    headroom = check_headroom(
        published,
        project_limit=project_limit,
        min_headroom_bytes=min_headroom,
    )
    for warning in headroom.warnings:
        print(f"::warning::{warning}")
    for failure in headroom.failures:
        print(f"::error::{failure}", file=sys.stderr)
    if headroom.failures:
        return 1
    print(
        f"PyPI headroom ok: {headroom.remaining_bytes} bytes "
        f"({headroom.remaining_bytes / 1_000_000:.1f} MB) free "
        f"(used {headroom.current_bytes} / {headroom.project_limit} bytes; "
        f"floor {headroom.min_headroom_bytes} bytes)"
    )
    return 0


def _run_wheel_mode(
    dist_dir: Path,
    project: str,
    *,
    file_limit: int,
    project_limit: int,
    fetch: Callable[[str], object] = fetch_project,
) -> int:
    wheels = local_wheels(dist_dir)
    for wheel in wheels:
        print(f"{wheel.size:>12}  {wheel.name}")
    try:
        published = published_files(fetch(project))
    except (OSError, ValueError, KeyError, json.JSONDecodeError) as error:
        print(
            f"::error::cannot establish the PyPI project's current size ({error}); "
            "refusing to publish without known headroom",
            file=sys.stderr,
        )
        return 1
    verdict = evaluate(
        wheels,
        published,
        file_limit=file_limit,
        project_limit=project_limit,
    )
    for warning in verdict.warnings:
        print(f"::warning::{warning}")
    for failure in verdict.failures:
        print(f"::error::{failure}", file=sys.stderr)
    if verdict.failures:
        return 1
    print(
        f"PyPI preflight ok: {len(wheels)} wheels, {verdict.new_bytes} new bytes, "
        f"project total {verdict.projected_bytes} bytes"
    )
    return 0


class _CliArgs(NamedTuple):
    dist: str
    project: str
    file_limit_bytes: int
    project_limit_bytes: int
    min_headroom_bytes: int | None


def parse_cli_args(parser: argparse.ArgumentParser, argv: list[str] | None) -> _CliArgs:
    raw = parser.parse_args(argv)
    return _CliArgs(
        dist=raw.dist,
        project=raw.project,
        file_limit_bytes=raw.file_limit_bytes,
        project_limit_bytes=raw.project_limit_bytes,
        min_headroom_bytes=raw.min_headroom_bytes,
    )


def main(
    argv: list[str] | None = None,
    *,
    fetch: Callable[[str], object] = fetch_project,
) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dist", default="dist")
    parser.add_argument("--project", default=PROJECT)
    parser.add_argument(
        "--file-limit-bytes", type=int, default=STORAGE.file_limit_bytes
    )
    parser.add_argument(
        "--project-limit-bytes", type=int, default=STORAGE.project_limit_bytes
    )
    parser.add_argument(
        "--min-headroom-bytes",
        type=int,
        default=None,
        help=(
            "Early headroom-only mode (no local --dist required): fail if "
            "project_limit - current_bytes < min_headroom_bytes"
        ),
    )
    args = parse_cli_args(parser, argv)
    project = args.project
    file_limit = args.file_limit_bytes
    project_limit = args.project_limit_bytes
    min_headroom = args.min_headroom_bytes
    dist_arg = args.dist

    if min_headroom is not None:
        return _run_headroom_mode(
            project,
            project_limit=project_limit,
            min_headroom=min_headroom,
            fetch=fetch,
        )
    return _run_wheel_mode(
        Path(dist_arg),
        project,
        file_limit=file_limit,
        project_limit=project_limit,
        fetch=fetch,
    )


if __name__ == "__main__":
    sys.exit(main())
