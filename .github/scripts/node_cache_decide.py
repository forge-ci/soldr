"""Pure node-cache policy. Callers supply observations and execute decisions."""

from dataclasses import dataclass
from typing import Literal

Action = Literal["local", "download", "skip"]
Trust = Literal["trusted", "internal", "fork"]
Publish = Literal["publish", "discard", "keep-private"]


@dataclass(frozen=True)
class Policy:
    rolling: bool = False
    self_validating: bool = False


POLICIES = {
    "tier-2": Policy(rolling=True, self_validating=True),
    "dylint-trees": Policy(),
    "dylint-driver": Policy(),
}


@dataclass(frozen=True)
class Request:
    key: str
    family: str = ""
    epoch: int = 0
    trust: Trust = "trusted"
    enabled: bool = True


@dataclass(frozen=True)
class Local:
    """The observed payload plus any verified manifest evidence."""

    key: str | None = None
    present: bool = False
    intact: bool = True
    dirty: bool = False
    stale_lease: bool = False
    waited_for_fill: bool = False
    trust: Trust = "trusted"
    epoch: int = 0
    schema: int = 1


@dataclass(frozen=True)
class Decision:
    action: Action
    reason: str
    private_clone: bool = False


def decide_legacy(*, warm: bool) -> Action:
    """Mirror the existing workflow's FORGE_NODE_CACHE_WARM step gate."""
    return "skip" if warm else "download"


def _key_matches(policy: Policy, request: Request, key: str) -> bool:
    return key == request.key or (
        policy.rolling
        and policy.self_validating
        and bool(request.family)
        and request.key.startswith(request.family)
        and key.startswith(request.family)
        and key != request.family
    )


def decide_restore(
    policy: Policy, request: Request, local: Local, remote: bool | None = None
) -> Decision:
    """A remote hint describes whether Actions can serve an entry, if known."""
    fallback: Action = "skip" if remote is False else "download"
    if not request.enabled or request.trust == "fork":
        return Decision(fallback, "disabled")
    if not local.present and local.key is None:
        if remote is True:
            return Decision(fallback, "remote-hit")
        return Decision(fallback, "cold")
    if (
        not local.present
        or not local.key
        or not local.intact
        or local.stale_lease
        or local.schema != 1
        or local.epoch != request.epoch
        or local.trust != "trusted"
        or not _key_matches(policy, request, local.key)
    ):
        return Decision(fallback, "local-stale")
    if local.dirty and not policy.self_validating:
        return Decision(fallback, "local-dirty")
    reason = "local-hit"
    if local.dirty:
        reason = "local-dirty"
    elif local.waited_for_fill:
        reason = "waited-for-fill"
    return Decision("local", reason, private_clone=request.trust == "internal")


@dataclass(frozen=True)
class Publication:
    action: Publish
    warning: bool = False


def decide_publish(
    *, trust: Trust, succeeded: bool, free_space_ok: bool = True
) -> Publication:
    """Return the publication decision and whether to warn about free space."""
    if not succeeded or trust == "fork":
        return Publication("discard")
    if not free_space_ok:
        return Publication("discard", warning=True)
    return Publication("keep-private" if trust == "internal" else "publish")


@dataclass(frozen=True)
class Entry:
    key: str
    bytes: int
    last_used_at: int
    leased: bool = False


@dataclass(frozen=True)
class Eviction:
    victims: list[Entry]
    warning: bool


def decide_evict(*, cap: int, entries: list[Entry], now: int, min_age: int) -> Eviction:
    """Plan whole-entry eviction for one budget and report an unmet cap."""
    remaining = sum(entry.bytes for entry in entries)
    victims = []
    for entry in sorted(entries, key=lambda entry: (entry.last_used_at, entry.key)):
        if remaining <= cap:
            break
        if not entry.leased and now - entry.last_used_at >= min_age:
            victims.append(entry)
            remaining -= entry.bytes
    return Eviction(victims, remaining > cap)
