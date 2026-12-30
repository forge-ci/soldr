"""ci.toml's `[cache.family]` declarations, as the budget the janitor enforces.

soldr#3618: `ci.toml` is the ONE place a cache family's key prefix and size
are declared. ci-lint reads it directly; `check_cache_budget.py` (the janitor
that deletes, and the budget verdict), `check_cache_ownership.py` (R6/R7),
`windows_guest_probe.py` and `measure_zccache_working_set.py` read it through
this module, so no second copy of a per-family byte number exists.

What `ci/cache-ownership.json` still contributes is not a size. Its
`family_groups` object maps every ci.toml family onto exactly one ownership
group, and per group records:

* `ci_toml_families` -- the member families (each must exist in ci.toml, and
  every ci.toml family must be a member of exactly one group);
* `entries` / `reserved` / `rationale` -- the ownership claims R7 checks;
* `evict` -- the janitor's eviction policy (`lru`, `newest`,
  `newest-per-lineage`, or absent for "never evict for budget"). ci.toml's
  own `evict` only accepts `"lru"`, so the policies this janitor needs beyond
  it cannot be spelled there;
* `store_cap_bytes` (zccache-unit only) -- the ON-DISK trim cap of the
  zccache store, a different quantity from its compressed Actions footprint;
* `node_store_cap_bytes` (zccache-unit only) -- the same cap on the Forge node
  path, where the store is published to later jobs and never saved to Actions.

`compose_budget` returns the janitor's historical `budget` shape: a group's
`key_prefixes` are its members' prefixes and its `max_bytes` is the SUM of
its members' footprints, computed exactly as ci-lint's CACHE-004 computes a
family footprint (`max x cardinality(per)`, or the sum of `shapes`).
`total_max_bytes` is the sum over all families and `fail_total_bytes` is
`[cache].budget`.

Standard library only (`tomllib`, Python >= 3.11): ci-pre.yml runs the
janitor with the runner image's own `python3`.
"""

# pyright: strict

from __future__ import annotations

import json
import pathlib
import re
import tomllib
from enum import Enum
from typing import Any, cast


class JsonMap(dict[str, Any]):
    """Typed JSON/TOML mapping boundary (PY-002)."""


class _ComposedGroups(dict[str, JsonMap]):
    """Group id -> composed budget group map (PY-002)."""


REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
CI_TOML = REPO_ROOT / "ci.toml"
OWNERSHIP_MANIFEST = REPO_ROOT / "ci" / "cache-ownership.json"

# ci-lint's size grammar (ci_lint/rules/cache_static.py `parse_size`): binary
# units, so "1GB" is 1 GiB. The janitor must parse sizes exactly as CACHE-004
# does, or the two would disagree about the same declaration.
SIZE_RE = re.compile(r"^(\d+(?:\.\d+)?)\s*(B|KB|MB|GB)$", re.IGNORECASE)
SIZE_UNITS: dict[str, int] = {"B": 1, "KB": 1024, "MB": 1024**2, "GB": 1024**3}

# `via` -> the key prefixes that producer writes, current first then legacy
# generations. Mirrors `ci_lint.cache.families.EXTERNAL_FAMILY_SHAPES` at the
# linter pinned by ci.toml's `linter`; only the producers this repository
# declares are listed. An unlisted `via` is an error, never a guess -- and a
# producer that bumps its prefix shows up as an unregistered key in the
# budget verdict, loudly.
VIA_PREFIXES: dict[str, tuple[str, ...]] = {
    # v3: zackees/setup-soldr#625 (live producer); v2 entries persist on main
    # and must stay registered so lineage pruning keeps reclaiming them.
    "setup-soldr:build-cache": (
        "setup-soldr-buildcache-v3-",
        "setup-soldr-buildcache-v2-",
    ),
    "setup-soldr:cargo-registry": ("setup-soldr-cargoregistry-v1-",),
    "setup-soldr:cook": ("cook-base-v3-", "cook-base-v2-"),
    "setup-soldr:soldr-mini": ("soldr-mini-v2-",),
    "setup-soldr:solo-toolchain": ("solo-toolchain-v3-",),
    "setup-uv": ("setup-uv-2-", "setup-uv-1-"),
}


class CacheFamilyError(ValueError):
    """ci.toml and the ownership groups cannot be composed into a budget."""


def parse_size(text: object) -> int | None:
    """`"2400MB"` -> bytes, as ci-lint parses it; `None` if unparseable."""
    if not isinstance(text, str):
        return None
    match = SIZE_RE.match(text.strip())
    if not match:
        return None
    return int(float(match.group(1)) * SIZE_UNITS[match.group(2).upper()])


class _CardinalityScope(Enum):
    PLATFORM = "platform"
    CROSS_PLATFORM = "cross-platform"
    OS = "os"
    SINGLE = "single"


def parse_cardinality_scope(per: object) -> _CardinalityScope:
    if per == "platform":
        return _CardinalityScope.PLATFORM
    if per == "cross-platform":
        return _CardinalityScope.CROSS_PLATFORM
    if per == "os":
        return _CardinalityScope.OS
    return _CardinalityScope.SINGLE


def cardinality(ci_toml: JsonMap, per: object) -> int:
    """`per`'s multiplier, as ci-lint's `_cardinality` computes it."""
    platforms_obj: object = ci_toml.get("platforms") or {}
    platforms = (
        cast(dict[str, JsonMap], platforms_obj)
        if isinstance(platforms_obj, dict)
        else {}
    )
    scope = parse_cardinality_scope(per)
    if scope is _CardinalityScope.PLATFORM:
        return len(platforms)
    if scope is _CardinalityScope.CROSS_PLATFORM:
        return max(len(platforms) - 1, 0)
    if scope is _CardinalityScope.OS:
        return len({spec.get("group") for spec in platforms.values()})
    return 1


def family_footprint(ci_toml: JsonMap, family_id: str, spec: JsonMap) -> int:
    """A family's steady bytes: the sum of its `shapes`, else `max x per`."""
    shapes_obj: object = spec.get("shapes") or {}
    shapes = (
        cast(dict[str, JsonMap], shapes_obj) if isinstance(shapes_obj, dict) else {}
    )
    if shapes:
        sizes = [parse_size(shape.get("max")) for shape in shapes.values()]
        if any(size is None for size in sizes):
            raise CacheFamilyError(
                f"ci.toml [cache.family.{family_id}].shapes has an unparseable max"
            )
        return sum(size for size in sizes if size is not None)
    max_bytes = parse_size(spec.get("max"))
    if max_bytes is None:
        raise CacheFamilyError(
            f"ci.toml [cache.family.{family_id}].max {spec.get('max')!r} is not a size"
        )
    return max_bytes * cardinality(ci_toml, spec.get("per"))


def family_prefixes(family_id: str, spec: JsonMap) -> tuple[str, ...]:
    """The key prefixes a family owns: its literal `prefix`, or its `via`'s."""
    # solo-tombstone-v1- explicitly owns metadata wrapping an inner layer key.
    # Never unwrap it: live solo-toolchain-v3- entries keep their original owner.
    literal = spec.get("prefix")
    if isinstance(literal, str) and literal:
        return (literal,)
    via = spec.get("via")
    if isinstance(via, str) and via in VIA_PREFIXES:
        return VIA_PREFIXES[via]
    raise CacheFamilyError(
        f"ci.toml [cache.family.{family_id}] has via = {via!r}, which "
        "cache_families.VIA_PREFIXES does not map to a key prefix; add it "
        "from ci_lint.cache.families at the pinned linter, or use `prefix`"
    )


def _attach_forge_budget(result: JsonMap, cache: JsonMap) -> JsonMap:
    raw = cache.get("forge-budget")
    if raw is None:
        return result
    parsed = parse_size(raw)
    if parsed is None or parsed <= 0:
        raise CacheFamilyError(
            f"ci.toml [cache].forge-budget {raw!r} is not a positive size"
        )
    result["forge_fail_total_bytes"] = parsed
    return result


def compose_budget(ci_toml: JsonMap, groups: object) -> JsonMap:
    """The janitor's `budget` object, derived from ci.toml + ownership groups."""
    cache_obj: object = ci_toml.get("cache") or {}
    cache: JsonMap = (
        cast(JsonMap, cache_obj) if isinstance(cache_obj, dict) else JsonMap()
    )
    families_obj: object = cache.get("family") or {}
    families: dict[str, JsonMap] = (
        cast(dict[str, JsonMap], families_obj) if isinstance(families_obj, dict) else {}
    )
    if not families:
        raise CacheFamilyError("ci.toml declares no [cache.family]")
    fail_total = parse_size(cache.get("budget"))
    if fail_total is None:
        raise CacheFamilyError(
            f"ci.toml [cache].budget {cache.get('budget')!r} is not a size"
        )
    if not isinstance(groups, dict) or not groups:
        raise CacheFamilyError("ci/cache-ownership.json has no 'family_groups' object")
    groups_map = cast(dict[str, object], groups)

    owner: dict[str, str] = {}
    composed = _ComposedGroups()
    for group_id, group_obj in groups_map.items():
        group = cast(JsonMap, group_obj) if isinstance(group_obj, dict) else None
        members_obj: object = (
            group.get("ci_toml_families") if group is not None else None
        )
        if not isinstance(members_obj, list) or not members_obj:
            raise CacheFamilyError(
                f"family_groups[{group_id!r}].ci_toml_families must be a non-empty list"
            )
        members = cast(list[str], members_obj)
        prefixes: list[str] = []
        max_bytes = 0
        for family_id in members:
            if family_id not in families:
                raise CacheFamilyError(
                    f"family_groups[{group_id!r}] names {family_id!r}, which ci.toml "
                    "[cache.family] does not declare"
                )
            if family_id in owner:
                raise CacheFamilyError(
                    f"ci.toml family {family_id!r} is in two groups: "
                    f"{owner[family_id]!r} and {group_id!r}"
                )
            owner[family_id] = group_id
            prefixes.extend(family_prefixes(family_id, families[family_id]))
            max_bytes += family_footprint(ci_toml, family_id, families[family_id])
        assert group is not None
        spec = JsonMap({k: v for k, v in group.items() if k != _CI_TOML_FAMILIES_KEY})
        spec.update(
            key_prefixes=prefixes, max_bytes=max_bytes, ci_toml_families=members
        )
        composed[group_id] = spec

    orphans = sorted(set(families) - set(owner))
    if orphans:
        raise CacheFamilyError(
            f"ci.toml families {orphans} belong to no ci/cache-ownership.json "
            "family_groups entry; add each to the group that owns its entries"
        )
    result = JsonMap(
        {
            "total_max_bytes": sum(
                int(spec["max_bytes"]) for spec in composed.values()
            ),
            "fail_total_bytes": fail_total,
            "families": composed,
        }
    )
    return _attach_forge_budget(result, cache)


def load_ci_toml(path: pathlib.Path = CI_TOML) -> JsonMap:
    with path.open("rb") as handle:
        return JsonMap(tomllib.load(handle))


_CI_TOML_FAMILIES_KEY = "ci_toml_families"
_BUDGET_KEY = "budget"
_FAMILY_GROUPS_KEY = "family_groups"


def with_budget(manifest: JsonMap, ci_toml_path: pathlib.Path = CI_TOML) -> JsonMap:
    """`manifest` with its `budget` composed from ci.toml.

    A manifest that already carries a literal `budget` (a test's synthetic
    fixture) is returned unchanged; the repository's manifest carries
    `family_groups` instead, and a guard test keeps it that way.
    """
    if _BUDGET_KEY in manifest or _FAMILY_GROUPS_KEY not in manifest:
        return manifest
    return JsonMap(
        {
            **manifest,
            "budget": compose_budget(
                load_ci_toml(ci_toml_path), manifest["family_groups"]
            ),
        }
    )


def load_manifest(
    path: pathlib.Path = OWNERSHIP_MANIFEST, ci_toml_path: pathlib.Path = CI_TOML
) -> JsonMap:
    """Read the ownership manifest and compose its budget from ci.toml."""
    manifest = cast(JsonMap, json.loads(path.read_text(encoding="utf-8")))
    return with_budget(manifest, ci_toml_path)


def lineage_of(key: str) -> str:
    """Group version changes, keeping each target and component set distinct."""
    # Toolchain pins include hex letters. Normalizing only digits would
    # protect every obsolete manifest as the newest entry in its own lineage.
    if key.startswith("target-archives-v1-"):
        return re.sub(r"-[0-9a-f]{64}$", "-#", key)
    return re.sub(r"[0-9]+", "#", key)
