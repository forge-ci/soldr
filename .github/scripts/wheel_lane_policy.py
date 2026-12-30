#!/usr/bin/env python3
"""Decide whether the `soldr wheel` cross-verification lane runs (soldr#2139).

The lane it gates is expensive: ubuntu-24.04 runners that build release wheels
through the blessed toolchain -- a cross build for `aarch64-unknown-linux-gnu`
and a host-target build for `x86_64-unknown-linux-gnu` (soldr#3432) -- then
unpack them and read the embedded binary's glibc requirements. soldr#1978
is an ongoing effort to cut CI spend, so this must not run on every PR.

Policy:

* every non-`pull_request` event (push to main, workflow_dispatch, schedule)
  runs it -- main is the branch a release is cut from, so the acceptance
  criterion is checked before it can matter;
* a pull request runs it only when it touches a path that can change what the
  wheel is or how it is tagged;
* an unclassifiable pull request (empty diff) fails *open* and runs, because a
  gate that silently stops gating is worse than one runner-minute.

Output is a matrix rather than a boolean so the caller can select the job's
matrix via `fromJSON`. An empty matrix means the job is never scheduled and
never allocates a runner, which a step-level `if:` would not achieve.

Usage:
    python3 .github/scripts/wheel_lane_policy.py
    python3 .github/scripts/wheel_lane_policy.py --github-output /dev/stdout
"""

from __future__ import annotations

import argparse
import asyncio
import json
import sys
from pathlib import Path, PurePosixPath
from typing import NamedTuple, Sequence

STDLIB_PYTHON_FLOOR = (3, 10)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"wheel_lane_policy.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

# Use typed Git client without an installed Python dependency.
_BOOT_ROOT = Path(__file__).resolve().parents[2]
for _p in (_BOOT_ROOT / "src", _BOOT_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncGitClient,
    AsyncGitOptions,
    DiffFilter,
    DiffRevision,
    OptionalLocks,
    Revision,
)

from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

# The cells the lane runs, both from an x86_64 ubuntu-24.04 host: a cross
# target, and (soldr#3432) the host target itself, which must get the same
# catalogue glibc-2.17 sysroot rather than the runner's glibc 2.39.
WHEEL_MATRIX = [
    {
        "name": "linux-arm64",
        "runner": "ubuntu-24.04",
        "target": "aarch64-unknown-linux-gnu",
        "expected_tag": "manylinux_2_17",
        "max_glibc": "2.17",
        "smoke_host_wheel": False,
    },
    {
        "name": "linux-x64-host",
        "runner": "ubuntu-24.04",
        "target": "x86_64-unknown-linux-gnu",
        "expected_tag": "manylinux_2_17",
        "max_glibc": "2.17",
        "smoke_host_wheel": True,
    },
]

# Exact files that decide what the wheel contains or claims.
WHEEL_FILES = frozenset(
    {
        "crates/soldr-cli/src/wheel_cmd.rs",
        "pyproject.toml",
        ".github/workflows/ci.yml",
        ".github/workflows/auto-release.yml",
        ".github/scripts/prepare_release_wheel.py",
        ".github/scripts/build_release_wheel.py",
        ".github/scripts/wheel_lane_policy.py",
        ".github/scripts/verify_wheel_glibc.py",
        ".github/scripts/verify_glibc_baseline.py",
    }
)


class Decision(NamedTuple):
    run: bool
    explanation: str


def _normalized(path: str) -> str:
    normalized = str(PurePosixPath(path.replace("\\", "/")))
    return normalized[2:] if normalized.startswith("./") else normalized


def is_wheel_relevant_path(path: str) -> bool:
    """Whether *path* can change the wheel's contents or its platform tag."""

    normalized = _normalized(path)
    return normalized in WHEEL_FILES


# stringly: edge
def _is_pull_request_event(event_name: str) -> bool:
    return event_name == "pull_request"


def decide_wheel_lane(
    *, event_name: str, changed_paths: Sequence[str], full: bool = False
) -> Decision:
    if full:
        return Decision(True, "full mode requires cross-wheel verification")
    if not _is_pull_request_event(event_name):
        return Decision(True, f"{event_name or 'non-PR'} event: always verify")
    if not changed_paths:
        return Decision(True, "empty diff cannot be classified; failing open")
    relevant = [path for path in changed_paths if is_wheel_relevant_path(path)]
    if relevant:
        return Decision(True, f"wheel-relevant path changed: {relevant[0]}")
    return Decision(False, "no wheel-relevant path changed")


async def _pull_request_paths(event: object) -> "list[str]":
    if not isinstance(event, dict):
        return []
    pull_request = event.get("pull_request")
    if not isinstance(pull_request, dict):
        return []
    base = pull_request.get("base")
    head = pull_request.get("head")
    if not isinstance(base, dict) or not isinstance(head, dict):
        return []
    base_sha = base.get("sha")
    head_sha = head.get("sha")
    if not isinstance(base_sha, str) or not isinstance(head_sha, str):
        return []
    return list(
        await AsyncGitClient(
            Path.cwd(), AsyncGitOptions(locks=OptionalLocks.GIT_DEFAULT)
        ).diff_paths(
            Revision(base_sha),
            DiffRevision(Revision(head_sha)),
            triple_dot=True,
            nul_terminated=False,
            no_renames=False,
            diff_filter=DiffFilter.ALL_CHANGES,
        )
    )


class _CliArgs(NamedTuple):
    event_name: str
    event_path: str
    github_output: str
    full: bool


def parse_cli_args(parser: argparse.ArgumentParser) -> _CliArgs:
    raw = parser.parse_args()
    return _CliArgs(
        event_name=raw.event_name,
        event_path=raw.event_path,
        github_output=raw.github_output,
        full=raw.full,
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--event-name", default=_env.get(EnvKey.GITHUB_EVENT_NAME, ""))
    parser.add_argument("--event-path", default=_env.get(EnvKey.GITHUB_EVENT_PATH, ""))
    parser.add_argument("--github-output", default=_env.get(EnvKey.GITHUB_OUTPUT, ""))
    parser.add_argument("--full", action="store_true")
    args = parse_cli_args(parser)

    event: "dict[str, object]" = {}
    if args.event_path and Path(args.event_path).is_file():
        event = json.loads(Path(args.event_path).read_text(encoding="utf-8"))
    paths = (
        asyncio.run(_pull_request_paths(event))
        if args.event_name == "pull_request" and not args.full
        else []
    )
    decision = decide_wheel_lane(
        event_name=args.event_name, changed_paths=paths, full=args.full
    )
    matrix = WHEEL_MATRIX if decision.run else []

    print(
        f"soldr wheel lane: {'run' if decision.run else 'skip'} ({decision.explanation})"
    )
    if not args.github_output:
        raise SystemExit("--github-output (or GITHUB_OUTPUT) is required")
    with Path(args.github_output).open("a", encoding="utf-8") as output:
        output.write(f"matrix={json.dumps(matrix)}\n")
        output.write(f"run_wheel_lane={'true' if decision.run else 'false'}\n")
        output.write(f"reason={decision.explanation}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
