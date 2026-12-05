#!/usr/bin/env python3
"""Decide which events write the GitHub Actions cache entries (soldr#4620).

GitHub scopes a cache entry to the ref that wrote it. An entry is readable by
that ref and by every branch whose base is the default branch, so only a
default-branch writer produces an entry other runs can use. A merge-queue
ref (``refs/heads/gh-readonly-queue/...``) is a fresh ref per queue entry:
nothing ever reads what it saves, so its saves cost upload time and cache
budget for nothing. A pull_request save would also be scoped to the PR merge
ref and would publish PR-built artifacts.

The writers are therefore ``push``, ``schedule`` and ``workflow_dispatch``
runs on ``refs/heads/main`` (the nightly is a schedule on main). A job that
holds a persistent node-cache slot never saves: an artifact lives in exactly
one store (docs/CI_CACHE.md); that gate stays on the workflow step.

Usage:
  actions_cache_save_policy.py --event EVENT --ref REF

Writes ``save=true|false`` to ``$GITHUB_OUTPUT`` when set and prints the
decision with its reason so the job log records why a save ran or not.
"""

from __future__ import annotations

import argparse
import os
import sys
from dataclasses import dataclass
from pathlib import Path

DEFAULT_REF = "refs/heads/main"
WRITER_EVENTS = frozenset({"push", "schedule", "workflow_dispatch"})


@dataclass(frozen=True)
class Decision:
    save: bool
    reason: str


def decide(event: str, ref: str) -> Decision:
    if ref.startswith("refs/heads/gh-readonly-queue/") or event == "merge_group":
        return Decision(False, "merge-queue ref: no later run can read its entries")
    if event not in WRITER_EVENTS:
        return Decision(False, f"event {event!r} is not a cache writer")
    if ref != DEFAULT_REF:
        return Decision(False, f"ref {ref!r} is not {DEFAULT_REF}")
    return Decision(True, f"{event} on {DEFAULT_REF} writes the shared entries")


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--event", required=True)
    parser.add_argument("--ref", required=True)
    args = parser.parse_args(argv)
    decision = decide(args.event, args.ref)
    value = "true" if decision.save else "false"
    print(f"actions cache save: {value} ({decision.reason})")
    if output := os.environ.get("GITHUB_OUTPUT"):
        with Path(output).open("a", encoding="utf-8") as handle:
            handle.write(f"save={value}\n")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
