#!/usr/bin/env python3
"""Report whether Signal confirms the Dell dispatcher pool is unavailable."""

from __future__ import annotations

import json
import os
import sys
from urllib.parse import urlencode
from urllib.request import urlopen

STDLIB_PYTHON_FLOOR = (3, 10)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"fleet_route.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

STATUS_URL = "https://signal.forge-ci.com/v1/pool"
DRAIN_REASONS = {"drain", "drained", "draining"}
DISPATCHER_MAX_AGE_SECONDS = 180


def _dispatcher_hosts(status: object, org: str) -> list[object] | None:
    if (
        not isinstance(status, dict)
        or status.get("schema") != "forge-ci.pool-status"
        or status.get("version") != 1
    ):
        return None
    orgs = status.get("orgs")
    entry = orgs.get(org.casefold()) if isinstance(orgs, dict) else None
    if not isinstance(entry, dict) or entry.get("state") != "ok":
        return None

    dispatcher = entry.get("dispatcher")
    if "dispatcher" in entry and dispatcher is None:
        return []
    hosts = dispatcher.get("hosts") if isinstance(dispatcher, dict) else None
    return hosts if isinstance(hosts, list) else None


def pool_unavailable(status: object, org: str, labels: list[str]) -> bool | None:
    """Return None if the pool status could not be established."""
    hosts = _dispatcher_hosts(status, org)
    if hosts is None:
        return None

    wanted = {label.casefold() for label in labels}
    unknown = False
    for host in hosts:
        if not isinstance(host, dict):
            unknown = True
            continue
        lane_labels = host.get("labels")
        if not isinstance(lane_labels, list) or not all(
            isinstance(label, str) for label in lane_labels
        ):
            unknown = True
            continue
        if not wanted.issubset(label.casefold() for label in lane_labels):
            continue
        age = host.get("age_s")
        if not isinstance(age, (int, float)) or isinstance(age, bool) or age < 0:
            unknown = True
            continue
        if age > DISPATCHER_MAX_AGE_SECONDS:
            continue
        hold = host.get("hold")
        reason = hold.get("reason") if isinstance(hold, dict) else None
        if not isinstance(reason, str) or reason not in DRAIN_REASONS:
            # A healthy or temporarily held lane can take the job when it frees up.
            return False
    return None if unknown else True


def main() -> int:
    org = os.environ["FLEET_ORG"]
    labels = json.loads(os.environ["FLEET_LABELS"])
    if (
        not isinstance(labels, list)
        or not labels
        or not all(isinstance(label, str) for label in labels)
    ):
        raise ValueError("FORGE_POOL_LABELS must be a JSON array of labels")
    try:
        query = urlencode({"org": org.casefold()})
        with urlopen(f"{STATUS_URL}?{query}", timeout=8) as response:
            status = json.load(response)
        unavailable = pool_unavailable(status, org, labels)
    except (OSError, ValueError):
        unavailable = None

    if unavailable is None:
        print("::warning title=fleet::Signal status unknown; queueing on forge-pool")
    elif unavailable:
        print("::notice title=fleet::No online, undrained dispatcher matches the pool")
    else:
        print("::notice title=fleet::An online, undrained dispatcher matches the pool")
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as out:
        out.write(f"pool-unavailable={str(unavailable is True).lower()}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
