#!/usr/bin/env python3
"""Decide whether a pull request may skip platform E2E validation.

A pull request whose every changed path is documentation or repository
metadata that cannot affect a shipped binary skips the platform fan-out
outright.  For everything else the ``fast-build`` label is the request
channel, honored only when the diff is otherwise unclassifiable as safe.
Pushes, empty diffs, and any unclassified path fail safe by running
everything.

The docs-only rule complements canonical CI's cheap docs path: its protected
``Lint`` context still reports, while the compiler/platform fan-out stays off.

Emits two outputs from one classification (soldr#3018):

``run_windows_e2e``
    The original gate, for the three Windows MSVC pairs.

``run_platform_e2e``
    The same decision, extended to the macOS pairs and the non-x64 Linux
    lanes.  A docs-only change used to pay for eight platform fan-outs; on
    macOS each of those also re-pays a 12-23 minute queue, which soldr#2996
    measured as the largest single source of CI wall-clock variance.

``e2e-linux-x64`` is deliberately NOT gated.  ``ci.yml`` calls the Linux
glibc lane the proof of life, and a proof of life that a heuristic can skip
is not one.  It is also the cheapest lane, so gating it saves least and
risks most.
"""

from __future__ import annotations

import argparse
import asyncio
import json
import sys
from dataclasses import asdict, dataclass
from pathlib import Path, PurePosixPath
from typing import NamedTuple, Protocol, Sequence

STDLIB_PYTHON_FLOOR = (3, 10)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"windows_e2e_policy.py needs Python >= "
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

FAST_BUILD_LABEL = "fast-build"


class Decision(NamedTuple):
    run: bool
    explanation: str


@dataclass(frozen=True)
class WindowsE2ePlan:
    """Typed platform E2E gating plan for `.github/workflows/ci.yml` (soldr#5607)."""

    run_windows_e2e: bool
    run_platform_e2e: bool
    summary: str

    def require_full_coverage(self) -> None:
        """Fail this prerequisite before any dependent platform job can start."""
        if not (self.run_windows_e2e and self.run_platform_e2e):
            raise ValueError(
                "Nightly or release validation requires all platform targets"
            )

    def to_plan_json(self) -> str:
        return json.dumps(asdict(self), separators=(",", ":"), ensure_ascii=True)


def _normalized(path: str) -> str:
    normalized = str(PurePosixPath(path.replace("\\", "/")))
    return normalized[2:] if normalized.startswith("./") else normalized


def is_low_risk_path(path: str) -> bool:
    """Return whether *path* is safe to omit Windows binary validation for."""

    normalized = _normalized(path)
    lowered = normalized.lower()
    name = PurePosixPath(lowered).name
    return (
        lowered.endswith(".md")
        or lowered.startswith("docs/")
        or lowered.startswith(".github/issue_template/")
        or lowered.startswith(".github/pull_request_template")
        or name.startswith("license")
    )


# stringly: edge
def _is_pull_request_event(event_name: str) -> bool:
    return event_name == "pull_request"


def decide_windows_e2e(
    *,
    event_name: str,
    labels: Sequence[str],
    changed_paths: Sequence[str],
    full: bool = False,
) -> Decision:
    if full:
        return Decision(True, "full mode requires every platform")
    if not _is_pull_request_event(event_name):
        return Decision(True, f"{event_name or 'non-PR'} events always run Windows E2E")
    if not changed_paths:
        return Decision(True, "empty diff cannot be classified safely")

    # A documentation/metadata-only PR skips the platform fan-out without
    # needing the fast-build label. Canonical CI's path-selection job also
    # skips its host build for this case; this second guard preserves that
    # result if the policy is reused independently. The label remains the
    # request channel for everything else.
    sensitive = [path for path in changed_paths if not is_low_risk_path(path)]
    if not sensitive:
        return Decision(False, "documentation/metadata-only change skips platform E2E")
    if FAST_BUILD_LABEL not in labels:
        return Decision(True, "fast-build label is absent")
    return Decision(True, f"platform-sensitive path changed: {sensitive[0]}")


async def _pull_request_paths(event: object) -> list[str]:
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


def _labels(event: dict) -> list[str]:
    if not isinstance(event, dict):
        return []
    pull_request = event.get("pull_request")
    if not isinstance(pull_request, dict):
        return []
    raw_labels = pull_request.get("labels")
    if not isinstance(raw_labels, list):
        return []
    return [
        name
        for label in raw_labels
        if isinstance(label, dict) and isinstance((name := label.get("name")), str)
    ]


class CliArgs(NamedTuple):
    event_name: str
    event_path: str
    github_output: str
    full: bool


class DecideWindowsE2e(Protocol):
    """`decide_windows_e2e`: whether the platform E2E lanes run for this event."""

    def __call__(
        self,
        *,
        event_name: str,
        labels: Sequence[str],
        changed_paths: Sequence[str],
        full: bool = False,
    ) -> Decision: ...


def parse_cli(argv: Sequence[str] | None = None) -> CliArgs:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--event-name", default=_env.get(EnvKey.GITHUB_EVENT_NAME, ""))
    parser.add_argument("--event-path", default=_env.get(EnvKey.GITHUB_EVENT_PATH, ""))
    parser.add_argument("--github-output", default=_env.get(EnvKey.GITHUB_OUTPUT, ""))
    parser.add_argument("--full", action="store_true")
    raw = parser.parse_args(argv)
    return CliArgs(
        event_name=raw.event_name,
        event_path=raw.event_path,
        github_output=raw.github_output,
        full=raw.full,
    )


def main(
    argv: Sequence[str] | None = None,
    *,
    decide: DecideWindowsE2e = decide_windows_e2e,
) -> int:
    args = parse_cli(argv)

    event: dict = {}
    if args.event_path:
        event = json.loads(Path(args.event_path).read_text(encoding="utf-8"))
    paths = (
        asyncio.run(_pull_request_paths(event))
        if args.event_name == "pull_request" and not args.full
        else []
    )
    decision = decide(
        event_name=args.event_name,
        labels=_labels(event),
        changed_paths=paths,
        full=args.full,
    )
    verdict = "run" if decision.run else "skip"
    print(
        f"Platform E2E (Windows + macOS + non-x64 Linux): {verdict} ({decision.explanation})"
    )
    if not args.github_output:
        raise SystemExit("--github-output (or GITHUB_OUTPUT) is required")
    plan = WindowsE2ePlan(
        run_windows_e2e=decision.run,
        run_platform_e2e=decision.run,
        summary=decision.explanation,
    )
    if args.full or not _is_pull_request_event(args.event_name):
        plan.require_full_coverage()
    with Path(args.github_output).open("a", encoding="utf-8") as output:
        output.write(f"plan={plan.to_plan_json()}\n")
        output.write(f"reason={plan.summary}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
