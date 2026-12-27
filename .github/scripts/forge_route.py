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

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import http.client
import json
import math
import re
import sys
import urllib.error
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import NoReturn, cast
from urllib.parse import urlencode
from urllib.request import urlopen

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "src"))
import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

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
SIGNAL_OPERATORS = "Forge-CI / Signal operators"
SIGNAL_AND_REPO_ADMINS = "Forge-CI / Signal operators and repository admins"

_CREDENTIAL_REDACT_RE = re.compile(
    r"(?i)\b(bearer|basic|token)\s+[A-Za-z0-9._~+/=-]+"
    r"|\b(?:ghp|ghs|gho|ghu|github_pat)_[A-Za-z0-9_]+"
    r"|(https?://)[^/\s@]+@"
    r"|([?&](?:token|access_token|key|secret|auth|sig|signature)=)[^&\s]+"
)


def _assert_never(value: NoReturn) -> NoReturn:
    raise AssertionError(f"unexpected value: {value!r}")


def _sanitize_text(raw: str) -> str:
    """Strip newlines and redact credentials/tokens before emitting diagnostics."""
    cleaned = " ".join(raw.replace("\r", " ").replace("\n", " ").split())

    def _replace(match: re.Match[str]) -> str:
        if match.group(2):
            return f"{match.group(2)}<redacted>@"
        if match.group(3):
            return f"{match.group(3)}<redacted>"
        return "<redacted>"

    return _CREDENTIAL_REDACT_RE.sub(_replace, cleaned)


class SignalProbeCategory(Enum):
    """Typed classification for Signal pool-status probe outcomes."""

    HEALTHY = "healthy"
    POOL_UNAVAILABLE = "pool-unavailable"
    MISSING_ORG = "missing-org"
    TIMEOUT = "signal-timeout"
    HTTP_ERROR = "signal-http-error"
    TRANSPORT_ERROR = "signal-transport-error"
    INVALID_JSON = "signal-invalid-json"
    MALFORMED_RESPONSE = "signal-malformed-response"


class RouteOutcome(Enum):
    """Typed routing decision outcome."""

    POOL_ELIGIBLE = "pool-eligible"
    FORK_PR = "fork-pr"
    MODE_HOSTED = "mode-hosted"
    NO_POOL_LABELS = "no-pool-labels"
    POOL_UNAVAILABLE = "pool-unavailable"
    SIGNAL_MISSING_ORG = "signal-missing-org"
    SIGNAL_TIMEOUT = "signal-timeout"
    SIGNAL_HTTP_ERROR = "signal-http-error"
    SIGNAL_TRANSPORT_ERROR = "signal-transport-error"
    SIGNAL_INVALID_JSON = "signal-invalid-json"
    SIGNAL_MALFORMED_RESPONSE = "signal-malformed-response"
    ROUTE_ERROR = "route-error"


class QuickPoolState(Enum):
    """Typed availability state for DigitalOcean `forge-quick` runners."""

    IDLE = "quick-idle"
    SATURATED = "quick-saturated"
    OFFLINE = "quick-offline"
    UNKNOWN = "quick-unknown"


class QuickRouteOutcome(Enum):
    """Typed selection outcome for `quick-runs-on` (DO -> Dell -> hosted)."""

    QUICK_IDLE = "quick-idle"
    QUICK_SATURATED_DELL_FALLBACK = "quick-saturated-dell-fallback"
    QUICK_SATURATED_STAY_QUICK = "quick-saturated-stay-quick"
    QUICK_OFFLINE_DELL_FALLBACK = "quick-offline-dell-fallback"
    QUICK_OFFLINE_HOSTED_LAST_RESORT = "quick-offline-hosted-last-resort"
    QUICK_DEFAULT = "quick-default"
    HOSTED = "hosted"


# stringly: edge
def _probe_category_wire(category: SignalProbeCategory) -> str:
    return category.value


# stringly: edge
def _route_outcome_wire(outcome: RouteOutcome) -> str:
    return outcome.value


# stringly: edge
def _quick_route_outcome_wire(outcome: QuickRouteOutcome) -> str:
    return outcome.value


@dataclass(frozen=True)
class SignalProbeResult:
    """Structured result from probing Signal's ``/v1/pool`` endpoint."""

    category: SignalProbeCategory
    http_status: int | None = None
    summary: str = ""
    owner: str = ""
    remediation: str = ""
    quick_state: QuickPoolState = QuickPoolState.UNKNOWN
    pool_has_capacity: bool = False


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
    outcome: RouteOutcome = RouteOutcome.POOL_ELIGIBLE
    selected_route: str = ""
    signal_probe: SignalProbeResult | None = None
    remediation: str | None = None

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


def _json_get(value: object, key: str) -> object:
    if not isinstance(value, dict):
        return None
    return cast(dict[str, object], value).get(key)


def _fork_from_event_payload(env: Mapping[str, str]) -> bool:
    event_path = env.get(EnvKey.GITHUB_EVENT_PATH.value, "").strip()
    if not event_path:
        return True
    try:
        payload: object = json.loads(Path(event_path).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return True
    pr = _json_get(payload, "pull_request")
    head = _json_get(pr, "head")
    head_repo = _json_get(head, "repo")
    head_full = _json_get(head_repo, "full_name")
    if not isinstance(head_full, str) or not head_full.strip():
        return True
    repo = _json_get(payload, "repository")
    base_full = env.get(EnvKey.GITHUB_REPOSITORY.value, "").strip() or (
        _json_get(repo, "full_name") or ""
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


# stringly: edge
def parse_route_event(raw: str) -> _RouteEvent:
    if raw == "pull_request":
        return _RouteEvent.PULL_REQUEST
    if raw == "pull_request_target":
        return _RouteEvent.PULL_REQUEST_TARGET
    return _RouteEvent.OTHER


# stringly: edge
def parse_pool_mode(raw: str) -> _PoolMode:
    return _PoolMode.HOSTED if raw.strip().lower() == "hosted" else _PoolMode.OTHER


def is_fork_pr(env: Mapping[str, str]) -> bool:
    """Fail closed for fork pull requests and ``pull_request_target``."""
    if _env.flag_value(env.get(EnvKey.FORGE_PR_IS_FORK.value, "")):
        return True
    event = parse_route_event(env.get(EnvKey.GITHUB_EVENT_NAME.value, "").strip())
    if event is _RouteEvent.PULL_REQUEST_TARGET:
        return True
    return event is _RouteEvent.PULL_REQUEST and _fork_from_event_payload(env)


def _parse_pool_labels(raw: str) -> list[str] | None:
    text = raw.strip()
    if not text:
        return None
    try:
        parsed: object = json.loads(text)
    except ValueError:
        return None
    if not isinstance(parsed, list) or not parsed:
        return None
    items = cast(list[object], parsed)
    labels: list[str] = []
    for label in items:
        if not isinstance(label, str) or not label.strip():
            return None
        labels.append(label.strip())
    return labels


@dataclass(frozen=True)
class _HostsParseResult:
    hosts: tuple[object, ...] | None
    error_detail: str | None = None


# stringly: edge
def _dispatcher_hosts(status: object, org: str) -> _HostsParseResult:
    if not isinstance(status, dict):
        return _HostsParseResult(None, "response root is not a JSON object")
    status_map = cast(dict[str, object], status)
    version = status_map.get("version")
    if (
        status_map.get("schema") != "forge-ci.pool-status"
        or isinstance(version, bool)
        or version != 1
    ):
        return _HostsParseResult(
            None, "unexpected schema or version (expected forge-ci.pool-status v1)"
        )
    orgs = status_map.get("orgs")
    if not isinstance(orgs, dict):
        return _HostsParseResult(None, "missing orgs object")
    entry = cast(dict[str, object], orgs).get(org.casefold())
    if not isinstance(entry, dict):
        return _HostsParseResult(None, "org entry missing from Signal response")
    entry_map = cast(dict[str, object], entry)
    if entry_map.get("state") != "ok":
        return _HostsParseResult(None, "org status state is not ok")
    dispatcher = entry_map.get("dispatcher")
    if "dispatcher" in entry_map and dispatcher is None:
        return _HostsParseResult(())
    hosts = _json_get(dispatcher, "hosts")
    if not isinstance(hosts, list):
        return _HostsParseResult(None, "dispatcher hosts list missing or non-list")
    return _HostsParseResult(tuple(cast(list[object], hosts)))


def _host_is_healthy_for(host: object, wanted: set[str]) -> bool | None:
    """Return True if host can serve `wanted`, False if not, None if malformed."""
    if not isinstance(host, dict):
        return None
    host_map = cast(dict[str, object], host)
    lane_labels = host_map.get("labels")
    if not isinstance(lane_labels, list):
        return None
    label_items = cast(list[object], lane_labels)
    parsed_labels: list[str] = []
    for label in label_items:
        if not isinstance(label, str):
            return None
        parsed_labels.append(label)
    if not wanted.issubset(label.casefold() for label in parsed_labels):
        return False
    age = host_map.get("age_s")
    if (
        not isinstance(age, (int, float))
        or isinstance(age, bool)
        or not math.isfinite(age)
        or age < 0
    ):
        return None
    if age > DISPATCHER_MAX_AGE_SECONDS:
        return False
    hold = host_map.get("hold")
    reason = _json_get(hold, "reason")
    return not (isinstance(reason, str) and reason.strip().casefold() in DRAIN_REASONS)


def _positive_metric(value: object) -> bool:
    return (
        isinstance(value, (int, float))
        and not isinstance(value, bool)
        and math.isfinite(value)
        and value > 0
    )


# stringly: edge
def _host_has_immediate_capacity(host: object, wanted: set[str]) -> bool:
    """True when a healthy matching Dell host can accept a job immediately."""
    if _host_is_healthy_for(host, wanted) is not True or not isinstance(host, dict):
        return False
    host_map = cast(dict[str, object], host)
    blocked = host_map.get("blocked_reason")
    if isinstance(blocked, str) and blocked.strip():
        return False
    return any(
        _positive_metric(host_map.get(metric)) for metric in ("idle", "room", "spare")
    )


@dataclass(frozen=True)
class _RunnerCounts:
    online: int
    busy: int


def _nonneg_int(value: object) -> int | None:
    if isinstance(value, int) and not isinstance(value, bool) and value >= 0:
        return value
    return None


# stringly: edge
def _parse_runner_entry(raw_runner: object, wanted: set[str]) -> _RunnerCounts | None:
    """Return runner counts if entry matches `wanted`, zero if non-matching, or None if malformed."""
    if not isinstance(raw_runner, dict):
        return None
    rmap = cast(dict[str, object], raw_runner)
    raw_labels = rmap.get("labels")
    if not isinstance(raw_labels, list):
        return None
    parsed_labels: list[str] = []
    for item in cast(list[object], raw_labels):
        if not isinstance(item, str):
            return None
        parsed_labels.append(item)
    if not wanted.issubset(lbl.casefold() for lbl in parsed_labels):
        return _RunnerCounts(0, 0)
    online = _nonneg_int(rmap.get("online"))
    busy = _nonneg_int(rmap.get("busy"))
    if online is None or busy is None:
        return None
    return _RunnerCounts(online, busy)


# stringly: edge
def _parse_quick_pool_state(
    status: object,
    org: str,
    quick_labels: Sequence[str] | None,
) -> QuickPoolState:
    """Inspect Signal's `orgs.<org>.runners` counts for `forge-quick`."""
    if not quick_labels or not isinstance(status, dict):
        return QuickPoolState.UNKNOWN
    orgs = cast(dict[str, object], status).get("orgs")
    entry = (
        cast(dict[str, object], orgs).get(org.casefold())
        if isinstance(orgs, dict)
        else None
    )
    if (
        not isinstance(entry, dict)
        or cast(dict[str, object], entry).get("state") != "ok"
    ):
        return QuickPoolState.UNKNOWN
    runners = cast(dict[str, object], entry).get("runners")
    if not isinstance(runners, list):
        return QuickPoolState.UNKNOWN
    wanted = {label.casefold() for label in quick_labels}
    total_online = 0
    total_busy = 0
    malformed = False
    for raw_runner in cast(list[object], runners):
        counts = _parse_runner_entry(raw_runner, wanted)
        if counts is None:
            malformed = True
            continue
        total_online += counts.online
        total_busy += counts.busy
    if total_online == 0:
        return QuickPoolState.UNKNOWN if malformed else QuickPoolState.OFFLINE
    return (
        QuickPoolState.IDLE if total_online > total_busy else QuickPoolState.SATURATED
    )


def diagnose_pool_status(
    status: object,
    org: str,
    labels: list[str],
    *,
    quick_labels: Sequence[str] | None = None,
) -> SignalProbeResult:
    """Evaluate a decoded Signal status payload into a typed probe result."""
    parsed = _dispatcher_hosts(status, org)
    if parsed.hosts is None:
        detail = parsed.error_detail or "malformed Signal status payload"
        return SignalProbeResult(
            category=SignalProbeCategory.MALFORMED_RESPONSE,
            http_status=200,
            summary=f"malformed Signal status response ({detail})",
            owner=SIGNAL_OPERATORS,
            remediation=(
                "Inspect Signal /v1/pool schema v1 response and dispatcher heartbeat "
                "serialization; workflows fall back to hosted until Signal returns "
                "a valid payload."
            ),
        )
    quick_state = _parse_quick_pool_state(status, org, quick_labels)
    wanted = {label.casefold() for label in labels}
    healthy_found = False
    has_capacity = False
    unknown = False
    for host in parsed.hosts:
        healthy = _host_is_healthy_for(host, wanted)
        if healthy is None:
            unknown = True
        elif healthy:
            healthy_found = True
            if _host_has_immediate_capacity(host, wanted):
                has_capacity = True
    if healthy_found:
        return SignalProbeResult(
            category=SignalProbeCategory.HEALTHY,
            http_status=200,
            summary="online undrained dispatcher matches the pool",
            quick_state=quick_state,
            pool_has_capacity=has_capacity,
        )
    if unknown:
        return SignalProbeResult(
            category=SignalProbeCategory.MALFORMED_RESPONSE,
            http_status=200,
            summary="malformed Signal host entry (invalid labels or age_s)",
            owner=SIGNAL_OPERATORS,
            remediation=(
                "Inspect Signal /v1/pool host records (labels and age_s fields); "
                "workflows fall back to hosted until Signal publishes valid host data."
            ),
            quick_state=quick_state,
        )
    return SignalProbeResult(
        category=SignalProbeCategory.POOL_UNAVAILABLE,
        http_status=200,
        summary="no online, undrained dispatcher matches the pool",
        owner=SIGNAL_OPERATORS,
        remediation=(
            "Wait for a matching Dell dispatcher to come online or exit drain; "
            "jobs run on hosted runners in the meantime."
        ),
        quick_state=quick_state,
    )


def pool_unavailable(status: object, org: str, labels: list[str]) -> bool | None:
    """Return None if pool status could not be established, True on outage."""
    probe = diagnose_pool_status(status, org, labels)
    match probe.category:
        case SignalProbeCategory.HEALTHY:
            return False
        case SignalProbeCategory.POOL_UNAVAILABLE:
            return True
        case (
            SignalProbeCategory.MISSING_ORG
            | SignalProbeCategory.TIMEOUT
            | SignalProbeCategory.HTTP_ERROR
            | SignalProbeCategory.TRANSPORT_ERROR
            | SignalProbeCategory.INVALID_JSON
            | SignalProbeCategory.MALFORMED_RESPONSE
        ):
            return None
        case _:
            _assert_never(probe.category)


def fetch_pool_status(org: str) -> object:
    query = urlencode({"org": org.casefold()})
    with urlopen(f"{STATUS_URL}?{query}", timeout=8) as response:
        return cast(object, json.load(response))


def _classify_http_error(code: int) -> SignalProbeResult:
    if code in (401, 403):
        return SignalProbeResult(
            category=SignalProbeCategory.HTTP_ERROR,
            http_status=code,
            summary=f"Signal rejected pool status request with HTTP {code}",
            owner=SIGNAL_AND_REPO_ADMINS,
            remediation=(
                "Verify Signal org access policy and routing configuration without "
                "broadening workflow permissions or exposing credentials."
            ),
        )
    if code == 429:
        return SignalProbeResult(
            category=SignalProbeCategory.HTTP_ERROR,
            http_status=code,
            summary="Signal rate-limited pool status request (HTTP 429)",
            owner=SIGNAL_OPERATORS,
            remediation=(
                "Check Signal rate limits and request bursts; reruns will resume "
                "pool routing once Signal returns HTTP 200."
            ),
        )
    if code >= 500:
        return SignalProbeResult(
            category=SignalProbeCategory.HTTP_ERROR,
            http_status=code,
            summary=f"Signal returned server error HTTP {code}",
            owner=SIGNAL_OPERATORS,
            remediation=(
                "Check Signal service health and upstream gateway; reruns will "
                "automatically return to the pool once Signal recovers."
            ),
        )
    return SignalProbeResult(
        category=SignalProbeCategory.HTTP_ERROR,
        http_status=code,
        summary=f"Signal rejected pool status request with HTTP {code}",
        owner=SIGNAL_OPERATORS,
        remediation=(
            "Verify the Signal /v1/pool endpoint and org query parameters; "
            "workflows continue safely on hosted runners meanwhile."
        ),
    )


def probe_signal_status(
    org: str,
    labels: list[str],
    *,
    quick_labels: Sequence[str] | None = None,
    fetch_status: Callable[[str], object] = fetch_pool_status,
) -> SignalProbeResult:
    """Query Signal and classify every transport, HTTP, JSON, or schema outcome."""
    if not org:
        return SignalProbeResult(
            category=SignalProbeCategory.MISSING_ORG,
            http_status=None,
            summary="no org configured for Signal pool status lookup",
            owner=SIGNAL_AND_REPO_ADMINS,
            remediation=(
                "Configure FORGE_ORG or ensure GITHUB_REPOSITORY_OWNER is passed to "
                "the route step."
            ),
        )
    try:
        payload = fetch_status(org)
    except urllib.error.HTTPError as exc:
        code = int(exc.code)
        return _classify_http_error(code)
    except TimeoutError:
        return SignalProbeResult(
            category=SignalProbeCategory.TIMEOUT,
            http_status=None,
            summary="timed out querying Signal pool status",
            owner=SIGNAL_OPERATORS,
            remediation=(
                "Check Signal service latency and runner egress connectivity; "
                "workflows continue on hosted runners until Signal responds."
            ),
        )
    except urllib.error.URLError as exc:
        if isinstance(exc.reason, TimeoutError):
            return SignalProbeResult(
                category=SignalProbeCategory.TIMEOUT,
                http_status=None,
                summary="timed out querying Signal pool status",
                owner=SIGNAL_OPERATORS,
                remediation=(
                    "Check Signal service latency and runner egress connectivity; "
                    "workflows continue on hosted runners until Signal responds."
                ),
            )
        reason_name = type(exc.reason).__name__
        return SignalProbeResult(
            category=SignalProbeCategory.TRANSPORT_ERROR,
            http_status=None,
            summary=f"transport error ({reason_name}) querying Signal pool status",
            owner=SIGNAL_OPERATORS,
            remediation=(
                "Check Signal ingress, DNS, TLS, and runner network egress; "
                "workflows continue safely on hosted runners meanwhile."
            ),
        )
    except (json.JSONDecodeError, ValueError):
        return SignalProbeResult(
            category=SignalProbeCategory.INVALID_JSON,
            http_status=None,
            summary="Signal returned invalid or unreadable JSON",
            owner=SIGNAL_OPERATORS,
            remediation=(
                "Inspect Signal /v1/pool output or reverse-proxy error bodies; "
                "workflows continue safely on hosted runners meanwhile."
            ),
        )
    except (http.client.HTTPException, OSError) as exc:
        return SignalProbeResult(
            category=SignalProbeCategory.TRANSPORT_ERROR,
            http_status=None,
            summary=f"transport error ({type(exc).__name__}) querying Signal pool status",
            owner=SIGNAL_OPERATORS,
            remediation=(
                "Check Signal ingress, TLS, and runner network stability; "
                "workflows continue safely on hosted runners meanwhile."
            ),
        )
    return diagnose_pool_status(payload, org, labels, quick_labels=quick_labels)


@dataclass(frozen=True)
class _ProbeOutcome:
    outcome: RouteOutcome
    detail: str


def _outcome_for_probe(probe: SignalProbeResult) -> _ProbeOutcome:
    match probe.category:
        case SignalProbeCategory.HEALTHY:
            return _ProbeOutcome(
                RouteOutcome.POOL_ELIGIBLE,
                _route_outcome_wire(RouteOutcome.POOL_ELIGIBLE),
            )
        case SignalProbeCategory.POOL_UNAVAILABLE:
            return _ProbeOutcome(
                RouteOutcome.POOL_UNAVAILABLE,
                _route_outcome_wire(RouteOutcome.POOL_UNAVAILABLE),
            )
        case SignalProbeCategory.MISSING_ORG:
            return _ProbeOutcome(
                RouteOutcome.SIGNAL_MISSING_ORG,
                _route_outcome_wire(RouteOutcome.SIGNAL_MISSING_ORG),
            )
        case SignalProbeCategory.TIMEOUT:
            return _ProbeOutcome(
                RouteOutcome.SIGNAL_TIMEOUT,
                _route_outcome_wire(RouteOutcome.SIGNAL_TIMEOUT),
            )
        case SignalProbeCategory.HTTP_ERROR:
            code = probe.http_status
            detail = (
                f"signal-http-{code}"
                if code is not None
                else _route_outcome_wire(RouteOutcome.SIGNAL_HTTP_ERROR)
            )
            return _ProbeOutcome(RouteOutcome.SIGNAL_HTTP_ERROR, detail)
        case SignalProbeCategory.TRANSPORT_ERROR:
            return _ProbeOutcome(
                RouteOutcome.SIGNAL_TRANSPORT_ERROR,
                _route_outcome_wire(RouteOutcome.SIGNAL_TRANSPORT_ERROR),
            )
        case SignalProbeCategory.INVALID_JSON:
            return _ProbeOutcome(
                RouteOutcome.SIGNAL_INVALID_JSON,
                _route_outcome_wire(RouteOutcome.SIGNAL_INVALID_JSON),
            )
        case SignalProbeCategory.MALFORMED_RESPONSE:
            return _ProbeOutcome(
                RouteOutcome.SIGNAL_MALFORMED_RESPONSE,
                _route_outcome_wire(RouteOutcome.SIGNAL_MALFORMED_RESPONSE),
            )
        case _:
            _assert_never(probe.category)


def _append_step_summary(env: Mapping[str, str], lines: Sequence[str]) -> None:
    summary_raw = env.get(EnvKey.GITHUB_STEP_SUMMARY.value, "").strip()
    if not summary_raw:
        return
    summary_path = Path(summary_raw)
    try:
        summary_path.parent.mkdir(parents=True, exist_ok=True)
        with summary_path.open("a", encoding="utf-8") as handle:
            handle.write("\n".join(lines) + "\n")
    except OSError as exc:
        print(
            f"::warning title=route::could not write GITHUB_STEP_SUMMARY: "
            f"{_sanitize_text(str(exc))}"
        )


def _emit_fallback_diagnostic(
    env: Mapping[str, str],
    probe: SignalProbeResult,
    *,
    selected_route: str,
    quick_runs_on: str,
) -> None:
    category_wire = _probe_category_wire(probe.category)
    status_text = (
        f"HTTP {probe.http_status}" if probe.http_status is not None else "n/a"
    )
    summary = _sanitize_text(probe.summary)
    owner = _sanitize_text(probe.owner or SIGNAL_OPERATORS)
    remediation = _sanitize_text(probe.remediation)
    print(
        f"::warning title=route::Signal probe failed "
        f"(category={category_wire}, status={status_text}): {summary}; "
        f"selected route={selected_route} (quick={quick_runs_on}). "
        f"Restore service: {owner} -- {remediation}"
    )
    _append_step_summary(
        env,
        [
            "### Runner Routing Fallback",
            "",
            f"- **Category**: `{category_wire}`",
            f"- **HTTP status**: `{status_text}`",
            f"- **Detail**: {summary}",
            f"- **Selected route**: `{selected_route}`",
            f"- **Quick route**: `{quick_runs_on}`",
            f"- **Who can restore service**: {owner}",
            f"- **Next step**: {remediation}",
            "",
        ],
    )


def _hosted_decision(
    hosted_json: str,
    *,
    unavailable: bool,
    reason: str,
    outcome: RouteOutcome,
    quick_runs_on: str | None = None,
    signal_probe: SignalProbeResult | None = None,
    remediation: str | None = None,
) -> RouteDecision:
    hosted_label = f"hosted ({json.loads(hosted_json)})"
    return RouteDecision(
        eligible=False,
        pool_unavailable=unavailable,
        lease_eligible=False,
        runs_on=hosted_json,
        quick_runs_on=quick_runs_on if quick_runs_on is not None else hosted_json,
        lease_fallback=hosted_json,
        detail=reason,
        outcome=outcome,
        selected_route=hosted_label,
        signal_probe=signal_probe,
        remediation=remediation,
    )


@dataclass(frozen=True)
class _QuickSelection:
    runs_on: str
    outcome: QuickRouteOutcome


def _select_quick_runs_on(
    quick_labels: list[str] | None,
    pool_labels: list[str] | None,
    hosted_json: str,
    *,
    probe: SignalProbeResult | None,
) -> _QuickSelection:
    """3-tier quick routing: DO forge-quick -> Dell forge-pool -> hosted last resort."""
    if quick_labels is None:
        return _QuickSelection(hosted_json, QuickRouteOutcome.HOSTED)
    quick_json = json.dumps(quick_labels)
    pool_json = json.dumps(pool_labels) if pool_labels is not None else None
    if probe is None:
        return _QuickSelection(quick_json, QuickRouteOutcome.QUICK_DEFAULT)
    pool_healthy = probe.category is SignalProbeCategory.HEALTHY
    match probe.quick_state:
        case QuickPoolState.IDLE:
            return _QuickSelection(quick_json, QuickRouteOutcome.QUICK_IDLE)
        case QuickPoolState.SATURATED:
            if pool_healthy and probe.pool_has_capacity and pool_json is not None:
                return _QuickSelection(
                    pool_json, QuickRouteOutcome.QUICK_SATURATED_DELL_FALLBACK
                )
            return _QuickSelection(
                quick_json, QuickRouteOutcome.QUICK_SATURATED_STAY_QUICK
            )
        case QuickPoolState.OFFLINE:
            if pool_healthy and pool_json is not None:
                return _QuickSelection(
                    pool_json, QuickRouteOutcome.QUICK_OFFLINE_DELL_FALLBACK
                )
            return _QuickSelection(
                hosted_json, QuickRouteOutcome.QUICK_OFFLINE_HOSTED_LAST_RESORT
            )
        case QuickPoolState.UNKNOWN:
            return _QuickSelection(quick_json, QuickRouteOutcome.QUICK_DEFAULT)
        case _:
            _assert_never(probe.quick_state)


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
    selected_hosted = f"hosted ({hosted})"

    if is_fork_pr(env):
        print(
            f"::notice title=route::Fork or untrusted PR event; "
            f"selected route={selected_hosted}"
        )
        return _hosted_decision(
            hosted_json,
            unavailable=False,
            reason=_route_outcome_wire(RouteOutcome.FORK_PR),
            outcome=RouteOutcome.FORK_PR,
            quick_runs_on=hosted_json,
        )

    quick_labels = _parse_pool_labels(env.get("FORGE_QUICK_LABELS", ""))
    quick_json = _resolve_quick_runs_on(env, hosted_json, fork_pr=False)

    if parse_pool_mode(env.get("FORGE_POOL_MODE", "")) is _PoolMode.HOSTED:
        print(
            f"::notice title=route::FORGE_POOL_MODE=hosted; "
            f"selected route={selected_hosted}"
        )
        return _hosted_decision(
            hosted_json,
            unavailable=False,
            reason=_route_outcome_wire(RouteOutcome.MODE_HOSTED),
            outcome=RouteOutcome.MODE_HOSTED,
            quick_runs_on=quick_json,
        )

    raw_labels = env.get("FORGE_POOL_LABELS") or env.get("FLEET_LABELS", "")
    labels = _parse_pool_labels(raw_labels)
    if labels is None:
        print(
            f"::notice title=route::FORGE_POOL_LABELS unset or invalid; "
            f"selected route={selected_hosted}"
        )
        return _hosted_decision(
            hosted_json,
            unavailable=False,
            reason=_route_outcome_wire(RouteOutcome.NO_POOL_LABELS),
            outcome=RouteOutcome.NO_POOL_LABELS,
            quick_runs_on=quick_json,
        )

    org = (
        env.get("FORGE_ORG")
        or env.get("FLEET_ORG")
        or env.get("GITHUB_REPOSITORY_OWNER")
        or ""
    ).strip()
    probe = probe_signal_status(
        org, labels, quick_labels=quick_labels, fetch_status=fetch_status
    )
    quick_selection = _select_quick_runs_on(
        quick_labels, labels, hosted_json, probe=probe
    )
    quick_json = quick_selection.runs_on
    probe_outcome = _outcome_for_probe(probe)
    outcome = probe_outcome.outcome
    reason = probe_outcome.detail

    if probe.category is SignalProbeCategory.POOL_UNAVAILABLE:
        print(
            f"::notice title=route::No online, undrained dispatcher matches the pool; "
            f"selected route={selected_hosted} "
            f"(quick={quick_json}, quick_reason={_quick_route_outcome_wire(quick_selection.outcome)}). "
            f"Restore service: {probe.owner}"
        )
        return _hosted_decision(
            hosted_json,
            unavailable=True,
            reason=reason,
            outcome=outcome,
            quick_runs_on=quick_json,
            signal_probe=probe,
            remediation=probe.remediation,
        )
    if probe.category is not SignalProbeCategory.HEALTHY:
        # soldr#5403 / soldr#5454: fail safe to hosted runners when Signal is
        # unreachable, rejects the request, or returns malformed data, while
        # surfacing a sanitized category, status, route, and restoration owner.
        _emit_fallback_diagnostic(
            env,
            probe,
            selected_route=selected_hosted,
            quick_runs_on=quick_json,
        )
        return _hosted_decision(
            hosted_json,
            unavailable=True,
            reason=reason,
            outcome=outcome,
            quick_runs_on=quick_json,
            signal_probe=probe,
            remediation=probe.remediation,
        )

    pool_json = json.dumps(labels)
    selected_pool = f"pool ({pool_json})"
    print(
        f"::notice title=route::An online, undrained dispatcher matches the pool; "
        f"selected route={selected_pool} "
        f"(quick={quick_json}, quick_reason={_quick_route_outcome_wire(quick_selection.outcome)})"
    )
    lease_class = env.get("FORGE_POOL_LEASE_CLASS", "").strip()
    return RouteDecision(
        eligible=True,
        pool_unavailable=False,
        lease_eligible=bool(lease_class),
        runs_on=pool_json,
        quick_runs_on=quick_json,
        lease_fallback=pool_json,
        detail=reason,
        outcome=outcome,
        selected_route=selected_pool,
        signal_probe=probe,
    )


def main() -> int:
    env = _env.snapshot()
    try:
        decision = decide_route(env)
    # Routing must never abort the job: fall back to hosted with a sanitized warning.
    # pylint: disable-next=broad-exception-caught
    except Exception as exc:
        hosted = env.get("FORGE_HOSTED_FALLBACK", "").strip() or DEFAULT_HOSTED_FALLBACK
        hosted_json = json.dumps(hosted)
        selected_hosted = f"hosted ({hosted})"
        exc_type = type(exc).__name__
        safe_msg = _sanitize_text(str(exc))
        remediation = (
            "Inspect the route job logs and forge_route.py; workflows continue "
            "safely on hosted runners meanwhile."
        )
        print(
            f"::warning title=route::forge_route failed "
            f"(category=route-error, exception={exc_type}): {safe_msg}; "
            f"selected route={selected_hosted}. Restore service: "
            f"{SIGNAL_AND_REPO_ADMINS} -- {remediation}"
        )
        _append_step_summary(
            env,
            [
                "### Runner Routing Fallback",
                "",
                f"- **Category**: `route-error` (`{exc_type}`)",
                f"- **Detail**: {safe_msg}",
                f"- **Selected route**: `{selected_hosted}`",
                f"- **Who can restore service**: {SIGNAL_AND_REPO_ADMINS}",
                f"- **Next step**: {remediation}",
                "",
            ],
        )
        decision = _hosted_decision(
            hosted_json,
            unavailable=False,
            reason=f"route-error:{exc_type}",
            outcome=RouteOutcome.ROUTE_ERROR,
            remediation=remediation,
        )
    output_path = env.get(EnvKey.GITHUB_OUTPUT.value, "").strip()
    if output_path:
        with Path(output_path).open("a", encoding="utf-8") as out:
            for entry in decision.output_entries():
                out.write(f"{entry.key}={entry.value}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
