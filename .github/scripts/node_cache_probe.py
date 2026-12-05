"""Report per-layer decisions and bracket the existing Actions restores."""

from __future__ import annotations

import json
import os
import re
import sys
import time
from dataclasses import dataclass
from pathlib import Path

from node_cache_decide import POLICIES, Local, Request, decide_legacy, decide_restore
from node_cache_domain import DYLINT_TREES, STATE_FILE


@dataclass(frozen=True)
class Observation:
    result: str
    downloaded_bytes: int | None = None


def replay_log(line: str) -> Observation:
    """Read transfer evidence from an actions/cache log in a replay scenario."""
    size = re.fullmatch(r"Cache Size: .*\(([0-9]+) B\)", line)
    if size:
        return Observation("hit", int(size[1]))
    if line.startswith("Cache not found for input keys:"):
        return Observation("miss", 0)
    raise ValueError(f"unrecognized cache log: {line}")


def observe(outcome: str, cache_hit: str, matched_key: str) -> Observation:
    """The restore action exposes match status but only logs transfer size."""
    if outcome == "skipped":
        return Observation("skip", 0)
    if outcome != "success":
        return Observation(outcome or "unknown")
    if matched_key or cache_hit == "true":
        return Observation("hit")
    if cache_hit == "false":
        return Observation("unknown")
    return Observation("miss", 0)


def probe(runner_temp: Path) -> None:
    env = os.environ
    held = env.get("FORGE_NODE_CACHE_HELD") == "1"
    warm = env.get("FORGE_NODE_CACHE_WARM") == "1"
    slot_file = runner_temp / STATE_FILE
    slot_path = slot_file.read_text(encoding="utf-8").strip() if held else ""
    slot = Path(slot_path) if slot_path else None
    host_ci = slot / "host-ci" if slot else None
    payloads = (
        {
            "tier-2": (host_ci / "cache/zccache/daemon-state",),
            "dylint-trees": tuple(
                slot / "dylint-trees" / tree for tree in DYLINT_TREES
            ),
            "dylint-driver": (host_ci / "dylint/drivers", host_ci / "dylint/prepared"),
        }
        if slot is not None and host_ci is not None
        else {}
    )
    for layer, policy in POLICIES.items():
        roots = payloads.get(layer, ())
        # Phase 1 supplies key-bound manifests. Directory presence and .warm
        # alone cannot establish freshness. Avoid walking any cache tree.
        local = Local(present=bool(roots) and all(root.is_dir() for root in roots))
        key = env[f"PROBE_{layer.upper().replace('-', '_')}_KEY"]
        family = env.get("PROBE_TIER_2_FAMILY", "") if policy.rolling else ""
        decision = decide_restore(policy, Request(key, family, enabled=held), local)
        print(
            json.dumps(
                {
                    "mode": "report-only",
                    "host": env.get("RUNNER_NAME"),
                    "layer": layer,
                    "key": key,
                    "held": held,
                    "warm": warm,
                    "payload_present": local.present,
                    "legacy_action": decide_legacy(warm=warm),
                    "action": decision.action,
                    "decision": decision.reason,
                }
            )
        )


def report(clock: Path, layer: str) -> None:
    now = time.monotonic()
    outcome = os.environ.get("PROBE_OUTCOME", "")
    observed = observe(
        outcome,
        os.environ.get("PROBE_CACHE_HIT", ""),
        os.environ.get("PROBE_MATCHED_KEY", ""),
    )
    elapsed = round(now - float(clock.read_text(encoding="utf-8")), 3)
    clock.write_text(str(now), encoding="utf-8")
    print(
        json.dumps(
            {
                "mode": "report-only",
                "layer": layer,
                "result": observed.result,
                "downloaded_bytes": observed.downloaded_bytes,
                "seconds": 0 if observed.result == "skip" else elapsed,
            }
        )
    )


@dataclass(frozen=True)
class FreshnessRecord:
    mode: str
    host: str | None
    layer: str
    key: str
    actions_cache_present: bool


def check_freshness(env: dict[str, str]) -> list[FreshnessRecord]:
    """Report missing exact main Actions cache entries on trusted Dell runs (soldr#4442)."""
    records: list[FreshnessRecord] = []
    for layer in ("dylint-trees", "dylint-driver"):
        prefix = f"FRESHNESS_{layer.upper().replace('-', '_')}"
        key = env.get(f"{prefix}_KEY", "")
        hit = env.get(f"{prefix}_HIT", "") == "true"
        record = FreshnessRecord(
            mode="freshness-check",
            host=env.get("RUNNER_NAME"),
            layer=layer,
            key=key,
            actions_cache_present=hit,
        )
        records.append(record)
        print(
            json.dumps(
                {
                    "mode": record.mode,
                    "host": record.host,
                    "layer": record.layer,
                    "key": record.key,
                    "actions_cache_present": record.actions_cache_present,
                }
            )
        )
        if not hit:
            print(
                f"::warning::actions cache fallback missing on main for {layer} "
                f"(key={key}); a hosted main run is needed to refresh it (soldr#4442)"
            )
    return records


def main() -> None:
    if sys.argv[1] == "check-freshness":
        check_freshness(dict(os.environ))
        return
    runner_temp = Path(os.environ["RUNNER_TEMP"])
    clock = runner_temp / "forge-node-cache-probe-clock"
    if sys.argv[1] == "probe":
        probe(runner_temp)
        clock.write_text(str(time.monotonic()), encoding="utf-8")
    else:
        report(clock, sys.argv[1])


if __name__ == "__main__":
    main()
