#!/usr/bin/env python3
"""Unified runner routing policy for Forge CI workflows (soldr#4653).

Replaces ``fleet_route.py`` and duplicated YAML ``runs-on`` kill-switch
expressions with one stdlib-only script run inside each workflow's ``route``
job. It evaluates fork safety, ``FORGE_POOL_MODE``, ``FORGE_POOL_LABELS``,
and Signal's live Dell dispatcher availability, then writes normalized JSON
runner outputs to ``GITHUB_OUTPUT`` so downstream jobs only read
``fromJSON(needs.route.outputs.<key>)``.

Outputs written to ``GITHUB_OUTPUT``:
  eligible          ``true`` / ``false``
  pool-unavailable  ``true`` / ``false``
  lease-eligible    ``true`` / ``false`` (eligible and ``FORGE_POOL_LEASE_CLASS`` set)
  runs-on           JSON runs-on value for pool jobs (or hosted fallback)
  quick-runs-on     JSON runs-on value for forge-quick jobs (or hosted fallback)
  lease-fallback    JSON fallback for ``actions/pool-select`` (Forge-ci first)
  reason            Machine-readable routing reason
"""

from __future__ import annotations

import http.client
import json
import math
import sys
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from urllib.parse import urlencode
from urllib.request import urlopen

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "src"))
from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position

STDLIB_PYTHON_FLOOR = (3, 10)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"forge_route.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

STATUS_URL = "https://signal.forge-ci.com/v1/pool"
DRAIN_REASONS = frozenset({"drain", "drained", "draining"})
DISPATCHER_MAX_AGE_SECONDS = 180
DEFAULT_HOSTED_FALLBACK = "ubuntu-24.04"


@dataclass(frozen=True)
class OutputEntry:
    """One ``key=value`` line written to ``GITHUB_OUTPUT``."""

    key: str
    value: str


@dataclass(frozen=True)
class RouteDecision:
    """Normalized routing decision for a workflow's ``route`` job."""

    eligible: bool
    pool_unavailable: bool
    lease_eligible: bool
    runs_on: str
    quick_runs_on: str
    lease_fallback: str
    detail: str

    def output_entries(self) -> tuple[OutputEntry, ...]:
        return (
            OutputEntry("eligible", str(self.eligible).lower()),
            OutputEntry("pool-unavailable", str(self.pool_unavailable).lower()),
            OutputEntry("lease-eligible", str(self.lease_eligible).lower()),
            OutputEntry("runs-on", self.runs_on),
            OutputEntry("quick-runs-on", self.quick_runs_on),
            OutputEntry("lease-fallback", self.lease_fallback),
            OutputEntry("reason", self.detail),
        )


def _fork_from_event_payload(env: Mapping[str, str]) -> bool:
    event_path = env.get("GITHUB_EVENT_PATH", "").strip()
    if not event_path:
        return True
    try:
        payload = json.loads(Path(event_path).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return True
    pr = payload.get("pull_request") if isinstance(payload, dict) else None
    head = pr.get("head") if isinstance(pr, dict) else None
    head_repo = head.get("repo") if isinstance(head, dict) else None
    head_full = head_repo.get("full_name") if isinstance(head_repo, dict) else None
    if not isinstance(head_full, str) or not head_full.strip():
        return True
    repo = payload.get("repository") if isinstance(payload, dict) else None
    base_full = env.get("GITHUB_REPOSITORY", "").strip() or (
        repo.get("full_name", "") if isinstance(repo, dict) else ""
    )
    if not isinstance(base_full, str) or not base_full.strip():
        return True
    return head_full.strip().casefold() != base_full.strip().casefold()


class _RouteEvent(Enum):
    PULL_REQUEST = "pull_request"
    PULL_REQUEST_TARGET = "pull_request_target"
    OTHER = "other"


class _PoolMode(Enum):
    HOSTED = "hosted"
    OTHER = "other"


def parse_route_event(raw: str) -> _RouteEvent:
    if raw == "pull_request":
        return _RouteEvent.PULL_REQUEST
    if raw == "pull_request_target":
        return _RouteEvent.PULL_REQUEST_TARGET
    return _RouteEvent.OTHER


def parse_pool_mode(raw: str) -> _PoolMode:
    return _PoolMode.HOSTED if raw.strip().lower() == "hosted" else _PoolMode.OTHER


def is_fork_pr(env: Mapping[str, str]) -> bool:
    """Fail closed for fork pull requests and ``pull_request_target``."""
    if _env.flag_value(env.get("FORGE_PR_IS_FORK", "")):
        return True
    event = parse_route_event(env.get("GITHUB_EVENT_NAME", "").strip())
    if event is _RouteEvent.PULL_REQUEST_TARGET:
        return True
    return event is _RouteEvent.PULL_REQUEST and _fork_from_event_payload(env)


def _parse_pool_labels(raw: str) -> list[str] | None:
    text = raw.strip()
    if not text:
        return None
    try:
        parsed = json.loads(text)
    except ValueError:
        return None
    if (
        not isinstance(parsed, list)
        or not parsed
        or not all(isinstance(label, str) and label.strip() for label in parsed)
    ):
        return None
    return [label.strip() for label in parsed]


# stringly: edge
def _dispatcher_hosts(status: object, org: str) -> list[object] | None:
    version = status.get("version") if isinstance(status, dict) else None
    if (
        not isinstance(status, dict)
        or status.get("schema") != "forge-ci.pool-status"
        or isinstance(version, bool)
        or version != 1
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


def _host_is_healthy_for(host: object, wanted: set[str]) -> bool | None:
    """Return True if host can serve `wanted`, False if not, None if malformed."""
    if not isinstance(host, dict):
        return None
    lane_labels = host.get("labels")
    if not isinstance(lane_labels, list) or not all(
        isinstance(label, str) for label in lane_labels
    ):
        return None
    if not wanted.issubset(label.casefold() for label in lane_labels):
        return False
    age = host.get("age_s")
    if (
        not isinstance(age, (int, float))
        or isinstance(age, bool)
        or not math.isfinite(age)
        or age < 0
    ):
        return None
    if age > DISPATCHER_MAX_AGE_SECONDS:
        return False
    hold = host.get("hold")
    reason = hold.get("reason") if isinstance(hold, dict) else None
    return not (isinstance(reason, str) and reason.strip().casefold() in DRAIN_REASONS)


def pool_unavailable(status: object, org: str, labels: list[str]) -> bool | None:
    """Return None if pool status could not be established, True on outage."""
    hosts = _dispatcher_hosts(status, org)
    if hosts is None:
        return None
    wanted = {label.casefold() for label in labels}
    unknown = False
    for host in hosts:
        healthy = _host_is_healthy_for(host, wanted)
        if healthy is None:
            unknown = True
        elif healthy:
            return False
    return None if unknown else True


def fetch_pool_status(org: str) -> object:
    query = urlencode({"org": org.casefold()})
    with urlopen(f"{STATUS_URL}?{query}", timeout=8) as response:
        return json.load(response)


def _hosted_decision(
    hosted_json: str,
    *,
    unavailable: bool,
    reason: str,
    quick_runs_on: str | None = None,
) -> RouteDecision:
    return RouteDecision(
        eligible=False,
        pool_unavailable=unavailable,
        lease_eligible=False,
        runs_on=hosted_json,
        quick_runs_on=quick_runs_on if quick_runs_on is not None else hosted_json,
        lease_fallback=hosted_json,
        detail=reason,
    )


def _resolve_quick_runs_on(
    env: Mapping[str, str], hosted_json: str, *, fork_pr: bool
) -> str:
    if fork_pr:
        return hosted_json
    quick_labels = _parse_pool_labels(env.get("FORGE_QUICK_LABELS", ""))
    return json.dumps(quick_labels) if quick_labels is not None else hosted_json


def decide_route(
    env: Mapping[str, str],
    *,
    fetch_status: Callable[[str], object] = fetch_pool_status,
) -> RouteDecision:
    """Compute the normalized routing decision from env and Signal status."""
    hosted = env.get("FORGE_HOSTED_FALLBACK", "").strip() or DEFAULT_HOSTED_FALLBACK
    hosted_json = json.dumps(hosted)

    if is_fork_pr(env):
        print("::notice title=route::Fork or untrusted PR event; routing to hosted")
        return _hosted_decision(
            hosted_json, unavailable=False, reason="fork-pr", quick_runs_on=hosted_json
        )

    quick_json = _resolve_quick_runs_on(env, hosted_json, fork_pr=False)

    if parse_pool_mode(env.get("FORGE_POOL_MODE", "")) is _PoolMode.HOSTED:
        print("::notice title=route::FORGE_POOL_MODE=hosted; routing to hosted")
        return _hosted_decision(
            hosted_json,
            unavailable=False,
            reason="mode-hosted",
            quick_runs_on=quick_json,
        )

    raw_labels = env.get("FORGE_POOL_LABELS") or env.get("FLEET_LABELS", "")
    labels = _parse_pool_labels(raw_labels)
    if labels is None:
        print(
            "::notice title=route::FORGE_POOL_LABELS unset or invalid; routing to hosted"
        )
        return _hosted_decision(
            hosted_json,
            unavailable=False,
            reason="no-pool-labels",
            quick_runs_on=quick_json,
        )

    org = (
        env.get("FORGE_ORG")
        or env.get("FLEET_ORG")
        or env.get("GITHUB_REPOSITORY_OWNER")
        or ""
    ).strip()
    unavailable: bool | None = None
    if org:
        try:
            unavailable = pool_unavailable(fetch_status(org), org, labels)
        except (OSError, ValueError, http.client.HTTPException):
            unavailable = None

    if unavailable is True:
        print("::notice title=route::No online, undrained dispatcher matches the pool")
        return _hosted_decision(
            hosted_json,
            unavailable=True,
            reason="pool-unavailable",
            quick_runs_on=quick_json,
        )
    if unavailable is None:
        # soldr#5403: fail safe to hosted runners when Signal is unreachable or
        # returns an unreadable status so jobs never stall indefinitely waiting
        # for an unreachable pool.
        print("::warning title=route::Signal status unknown; falling back to hosted")
        return _hosted_decision(
            hosted_json,
            unavailable=True,
            reason="pool-status-unknown",
            quick_runs_on=quick_json,
        )
    print("::notice title=route::An online, undrained dispatcher matches the pool")

    pool_json = json.dumps(labels)
    lease_class = env.get("FORGE_POOL_LEASE_CLASS", "").strip()
    return RouteDecision(
        eligible=True,
        pool_unavailable=False,
        lease_eligible=bool(lease_class),
        runs_on=pool_json,
        quick_runs_on=quick_json,
        lease_fallback=pool_json,
        detail="pool-eligible",
    )


def main() -> int:
    env = _env.snapshot()
    try:
        decision = decide_route(env)
    # Routing must never abort the job: fall back to hosted with a warning.
    # pylint: disable-next=broad-exception-caught
    except Exception as exc:
        hosted = env.get("FORGE_HOSTED_FALLBACK", "").strip() or DEFAULT_HOSTED_FALLBACK
        hosted_json = json.dumps(hosted)
        print(f"::warning title=route::forge_route failed ({exc}); routing to hosted")
        decision = _hosted_decision(
            hosted_json,
            unavailable=False,
            reason=f"route-error:{type(exc).__name__}",
        )
    output_path = env.get("GITHUB_OUTPUT", "").strip()
    if output_path:
        with Path(output_path).open("a", encoding="utf-8") as out:
            for entry in decision.output_entries():
                out.write(f"{entry.key}={entry.value}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
