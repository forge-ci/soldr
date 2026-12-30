"""Bind the shared Linux source driver to its producing workflow job (#5897)."""

# pyright: strict
from __future__ import annotations

import argparse
import json
import re
import sys
import tempfile
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import NamedTuple, TypedDict

# Isolated-mode CI removes the script directory from the search path.
_SCRIPTS_DIR = Path(__file__).resolve().parent
if str(_SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPTS_DIR))  # pyright: ignore[reportSysPathMutation]

import ci_artifact_archive  # noqa: E402
import forge_artifact_transfer as forge  # noqa: E402

import soldr._env as _env  # noqa: E402
from soldr._env import EnvKey  # noqa: E402

ARCHIVE = "soldr-ci-bootstrap-linux-gnu.tar.zst"


class Route(Enum):
    FORGE = "forge"
    GITHUB = "github"


@dataclass(frozen=True)
class Build:
    repo: str
    run: int
    attempt: int
    sha: str

    def __post_init__(self) -> None:
        if not re.fullmatch(r"[\w.-]+/[\w.-]+", self.repo) or not re.fullmatch(
            r"[0-9a-f]{40}", self.sha
        ):
            raise ValueError("invalid bootstrap repository or checkout")
        if min(self.run, self.attempt) < 1:
            raise ValueError("invalid workflow run or attempt")

    @property
    def key(self) -> str:
        # The artifact service scopes OIDC leases to soldr/<run>/<attempt>/.
        return f"soldr/{self.run}/{self.attempt}/{self.repo}/{self.sha}/{ARCHIVE}"


@dataclass(frozen=True)
class Receipt:
    route: Route
    build: Build
    digest: forge.FileDigest

    # stringly: edge
    def encode(self) -> str:
        return f"{self.route.value}:{self.build.key}:{self.digest.size_bytes}:{self.digest.sha256}"

    @classmethod
    def parse(cls, value: str, expected: Build) -> Receipt:
        route, key, size, digest = value.split(":")
        # Consumers can be retried without the producer. Never probe other attempts.
        parts = key.split("/")
        if len(parts) != 7:
            raise ValueError("invalid bootstrap key")
        attempt = int(parts[2])
        producer = Build(expected.repo, expected.run, attempt, expected.sha)
        if key != producer.key or attempt > expected.attempt:
            raise ValueError("wrong bootstrap producer")
        if not re.fullmatch(r"[0-9a-f]{64}", digest) or int(size) <= 0:
            raise ValueError("invalid bootstrap digest or length")
        return cls(
            Route(route),
            producer,
            forge.FileDigest(size_bytes=int(size), sha256=digest),
        )


def publish(build: Build, path: Path, *, trusted: bool) -> Receipt:
    digest = forge.sha256_file(path)
    if not digest.size_bytes:
        raise ValueError("empty bootstrap archive")
    route = Route.GITHUB
    if (
        trusted
        and build.repo == "forge-ci/soldr"
        and _env.get(EnvKey.FORGE_ARTIFACT_CACHE_URL)
    ):
        if forge.queue_local_archive(build.key, path, digest):
            route = Route.FORGE
    return Receipt(route, build, digest)


def check_driver(directory: Path, sha: str) -> None:
    marker = directory / "source-sha"
    driver = directory / "soldr"
    if driver.is_symlink() or not driver.is_file() or driver.stat().st_size == 0:
        raise ValueError("missing or invalid bootstrap driver")
    if marker.is_symlink() or marker.read_text(encoding="ascii").strip() != sha:
        raise ValueError("wrong bootstrap checkout")


def consume(receipt: Receipt, dest: Path) -> None:
    dest.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=dest) as work:
        stage = Path(work)
        path = dest / ARCHIVE
        if receipt.route is Route.FORGE:
            path = stage / ARCHIVE
            # The Python transport reads in bounded chunks, waiting on the
            # daemon, LAN or authorized stream. The workflow bounds total time.
            status = forge.main(
                [
                    "fetch",
                    "--force-python",
                    "--oidc",
                    "--wait-secs",
                    "240",
                    "--key",
                    receipt.build.key,
                    "--out",
                    str(path),
                ]
            )
            if status:
                raise RuntimeError("bootstrap fetch failed")
        if path.is_symlink() or forge.sha256_file(path) != receipt.digest:
            raise ValueError("bootstrap archive length or SHA-256 mismatch")
        ci_artifact_archive.unpack(archive=path, dest=stage, remove_archive=True)
        check_driver(stage, receipt.build.sha)
        (stage / "source-sha").replace(dest / "source-sha")
        (stage / "soldr").replace(dest / "soldr")


# stringly: edge
def trusted_producer(
    build: Build, runner: str, event: str, head_repo: str, permission: str
) -> bool:
    if runner != "self-hosted":
        return False
    if event == "pull_request":
        return head_repo == build.repo and permission in {"admin", "maintain", "write"}
    return event in {"push", "merge_group", "schedule", "workflow_dispatch"}


class _Repo(TypedDict):
    full_name: str


class _Head(TypedDict):
    repo: _Repo


class _PR(TypedDict):
    head: _Head


class _Event(TypedDict):
    pull_request: _PR


def parse_head_repository() -> str:
    if _env.get(EnvKey.GITHUB_EVENT_NAME) != "pull_request":
        return ""
    payload: _Event = json.loads(
        Path(_env.require(EnvKey.GITHUB_EVENT_PATH)).read_text(encoding="utf-8")
    )
    return payload["pull_request"]["head"]["repo"]["full_name"]


class _PublishArgs(NamedTuple):
    sha: str
    runner: str
    permission: str


class _ConsumeArgs(NamedTuple):
    sha: str
    receipt: str


class _CheckArgs(NamedTuple):
    sha: str


def parse_cli_args(
    parser: argparse.ArgumentParser,
) -> _PublishArgs | _ConsumeArgs | _CheckArgs:
    raw = parser.parse_args()
    if raw.command == "publish":
        return _PublishArgs(sha=raw.sha, runner=raw.runner, permission=raw.permission)
    if raw.command == "consume":
        return _ConsumeArgs(sha=raw.sha, receipt=raw.receipt)
    if raw.command == "check":
        return _CheckArgs(sha=raw.sha)
    return parser.error("unknown subcommand")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sha", required=True)
    commands = parser.add_subparsers(dest="command", required=True)
    pub = commands.add_parser("publish")
    pub.add_argument("--runner", required=True)
    pub.add_argument("--permission", required=True)
    commands.add_parser("consume").add_argument("--receipt", required=True)
    commands.add_parser("check")
    args = parse_cli_args(parser)
    build = Build(
        _env.require(EnvKey.GITHUB_REPOSITORY),
        int(_env.require(EnvKey.GITHUB_RUN_ID)),
        int(_env.require(EnvKey.GITHUB_RUN_ATTEMPT)),
        args.sha,
    )
    temp = Path(_env.require(EnvKey.RUNNER_TEMP))
    if isinstance(args, _CheckArgs):
        check_driver(temp / "soldr-bin", build.sha)
    elif isinstance(args, _PublishArgs):
        receipt = publish(
            build,
            temp / "soldr-bootstrap-artifact" / ARCHIVE,
            trusted=trusted_producer(
                build,
                args.runner,
                _env.require(EnvKey.GITHUB_EVENT_NAME),
                parse_head_repository(),
                args.permission,
            ),
        )
        with Path(_env.require(EnvKey.GITHUB_OUTPUT)).open(
            "a", encoding="utf-8"
        ) as out:
            print(f"receipt={receipt.encode()}", file=out)
        print(
            f"bootstrap route={receipt.route.value} bytes={receipt.digest.size_bytes} attempt={build.attempt}"
        )
    else:
        consume(Receipt.parse(args.receipt, build), temp / "soldr-bin")


if __name__ == "__main__":
    try:
        main()
    except Exception as exc:
        # Signed download URLs and auth response bodies must not enter job logs.
        sys.exit(f"Bootstrap artifact failed ({type(exc).__name__})")
