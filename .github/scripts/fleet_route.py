#!/usr/bin/env python3
"""Decide the runs-on value of ci.yml's pool jobs (the `fleet` selector job).

A static `vars.FORGE_POOL_LABELS` choice left gating jobs queued forever
when the Dell pool was offline: GitHub never re-routes a queued job. The
`fleet` job runs forge-ci/ci.yml `actions/pool-select` once per run (it asks
signal.forge-ci.com whether forge-pool has room) and this script turns that
answer into the one JSON runs-on value every pool job reads through
`needs.fleet.outputs.runs-on`.

Inputs (environment):

* FLEET_MODE: `vars.FORGE_POOL_MODE`, the kill switch editable without a
  commit. `hosted` forces GitHub-hosted, `pool` forces the pool labels
  without asking signal, anything else (default) is `auto`.
* FLEET_LABELS: `vars.FORGE_POOL_LABELS` (JSON array); empty means hosted.
* FLEET_SELECTED: pool-select's `runs-on` output; empty when the step was
  skipped, failed or timed out.
* FLEET_SAME_REPO: `true` unless the event is a fork pull request. A fork
  always runs hosted: self-hosted runners never run untrusted fork code.

Cost guard: the only hosted answer is standard `ubuntu-24.04`; any other
selector answer (large, macOS, malformed) that is not exactly the pool
labels becomes `ubuntu-24.04`. Every decision is logged as a notice.
"""

from __future__ import annotations

import json
import os
import sys
from dataclasses import dataclass

STDLIB_PYTHON_FLOOR = (3, 10)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"fleet_route.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

HOSTED = "ubuntu-24.04"


@dataclass(frozen=True)
class Route:
    """The JSON runs-on value for the pool jobs and why it was chosen."""

    runs_on: str
    reason: str


def _labels(text: str) -> list[str] | None:
    try:
        value = json.loads(text)
    except ValueError:
        return None
    if isinstance(value, list) and value and all(isinstance(x, str) for x in value):
        return value
    return None


def decide(*, mode: str, labels: str, selected: str, same_repo: str) -> Route:
    """Choose the pool jobs' runs-on."""
    hosted = json.dumps(HOSTED)
    if same_repo != "true":
        return Route(hosted, "fork pull request: hosted")
    pool = _labels(labels) if labels else None
    if pool is None:
        return Route(hosted, "FORGE_POOL_LABELS unset or invalid: hosted")
    mode = mode.strip().lower()
    if mode == "hosted":
        return Route(hosted, "kill switch FORGE_POOL_MODE=hosted")
    if mode == "pool":
        return Route(
            json.dumps(pool), "kill switch FORGE_POOL_MODE=pool: pool without selection"
        )
    if not selected:
        return Route(
            hosted,
            "no selector answer (pool-select skipped, failed or timed out): hosted",
        )
    if _labels(selected) == pool:
        return Route(json.dumps(pool), "pool-select: forge-pool has room")
    return Route(hosted, f"pool-select answered {selected[:60]!r}: standard hosted")


def main() -> int:
    route = decide(
        mode=os.environ.get("FLEET_MODE", ""),
        labels=os.environ.get("FLEET_LABELS", ""),
        selected=os.environ.get("FLEET_SELECTED", ""),
        same_repo=os.environ.get("FLEET_SAME_REPO", ""),
    )
    print(f"::notice title=fleet::runs-on {route.runs_on} ({route.reason})")
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as out:
        out.write(f"runs-on={route.runs_on}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
