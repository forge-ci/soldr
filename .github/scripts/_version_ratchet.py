#!/usr/bin/env python3
"""Reusable version-gated ratchet & feature-gate GC engine (#5675).

Allows any static ratchet or temporary feature flag in ``forge-ci/soldr`` to
bind lifecycle milestones to ``[workspace.package].version`` in ``Cargo.toml``:

1. **Scheduled debt burn-down (``VersionCap`` / ``evaluate_version_caps``):**
   At earlier versions, future caps stay dormant while the per-file baseline
   prevents regressions. Once workspace version >= ``at_version``, CI fails
   until ``counts_by_scope[scope] <= max_total``.
2. **Stale zero-cap garbage collection (``retire_at`` / ``evaluate_stale_caps``):**
   Once a zero-cap (``max_total == 0``) has reached ``actual == 0`` AND
   workspace version >= ``retire_at``, CI flags it for GC and promotion from a
   version-gated baseline into a permanent un-gated hard ban.
3. **Feature-flag / risky-feature promotion & GC (``FeatureGate`` / ``evaluate_expired_gates``):**
   Once workspace version >= ``promote_at``, CI flags the temporary gate so the
   author promotes the validated feature to always-on (un-gated) and removes
   the temporary flag/fallback (or deletes the failed experiment) plus its
   manifest entry.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import re
import tomllib
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import NewType, cast

_CORE_SEMVER_RE = re.compile(r"^v?(\d+)\.(\d+)\.(\d+)$")


@dataclass(frozen=True, order=True)
class SemVer:
    """Core semantic version (major, minor, patch) with numeric tuple ordering."""

    major: int
    minor: int
    patch: int

    def format(self) -> str:
        return f"{self.major}.{self.minor}.{self.patch}"


CapScope = NewType("CapScope", str)


@dataclass(frozen=True)
class VersionCap:
    """One scheduled ratchet ceiling that activates once workspace >= ``at_version``."""

    at_version: SemVer
    scope: CapScope
    max_total: int
    rationale: str
    retire_at: SemVer | None = None


@dataclass(frozen=True)
class VersionCapViolation:
    """Structured failure when an active ``VersionCap`` is exceeded."""

    current_version: SemVer
    cap: VersionCap
    actual: int

    def format_message(self) -> str:
        return (
            f"  VERSION CAP [{self.cap.scope}] at v{self.cap.at_version.format()} "
            f"(workspace is v{self.current_version.format()}): "
            f"actual={self.actual} > max_total={self.cap.max_total} — "
            f"{self.cap.rationale}"
        )


@dataclass(frozen=True)
class StaleCapViolation:
    """Structured GC notice when a completed zero-cap reaches ``retire_at``."""

    current_version: SemVer
    cap: VersionCap
    actual: int

    def format_message(self) -> str:
        retire = (
            self.cap.retire_at.format()
            if self.cap.retire_at is not None
            else self.cap.at_version.format()
        )
        return (
            f"  STALE CAP GC [{self.cap.scope}] retire_at=v{retire} "
            f"(workspace is v{self.current_version.format()}, actual={self.actual}): "
            "cap reached 0 — garbage-collect this temporary version-gated baseline "
            "entry and promote it into a permanent un-gated hard ban "
            f"({self.cap.rationale})"
        )


@dataclass(frozen=True)
class FeatureGate:
    """One time-boxed feature flag / risky-feature gate with a promotion deadline."""

    id: str
    introduced_at: SemVer
    promote_at: SemVer
    description: str
    issue: str
    paths: tuple[str, ...]


@dataclass(frozen=True)
class ExpiredGateViolation:
    """Structured GC/promotion failure once workspace >= ``gate.promote_at``."""

    current_version: SemVer
    gate: FeatureGate

    def format_message(self) -> str:
        paths_text = ", ".join(self.gate.paths)
        return (
            f"  EXPIRED GATE [{self.gate.id}] ({self.gate.issue}) "
            f"introduced_at=v{self.gate.introduced_at.format()} "
            f"promote_at=v{self.gate.promote_at.format()} "
            f"(workspace is v{self.current_version.format()}): "
            f"{self.gate.description} — promote the validated feature to always-on "
            "(un-gated) and garbage-collect the temporary flag/fallback (or remove "
            f"the experiment), then delete this manifest entry. Paths: {paths_text}"
        )


def parse_semver(raw: str) -> SemVer:
    """Parse a ``X.Y.Z`` SemVer string (stripping any ``-pre`` or ``+build`` suffix)."""
    cleaned = raw.strip()
    core = cleaned.split("+", 1)[0].split("-", 1)[0]
    match = _CORE_SEMVER_RE.fullmatch(core)
    if match is None:
        raise ValueError(f"invalid SemVer version: {raw!r}")
    return SemVer(
        major=int(match.group(1)),
        minor=int(match.group(2)),
        patch=int(match.group(3)),
    )


def parse_workspace_version(raw_toml: str, source: Path | str = "Cargo.toml") -> SemVer:
    """Parse ``[workspace.package].version`` from a Cargo.toml payload."""
    manifest = cast(dict[str, object], tomllib.loads(raw_toml))
    workspace = manifest.get("workspace")
    package = (
        cast(dict[str, object], workspace).get("package")
        if isinstance(workspace, dict)
        else None
    )
    version = (
        cast(dict[str, object], package).get("version")
        if isinstance(package, dict)
        else None
    )
    if not isinstance(version, str):
        raise ValueError(f"{source} is missing string [workspace.package].version")
    return parse_semver(version)


def read_workspace_version(repo_root: Path) -> SemVer:
    """Read and parse ``[workspace.package].version`` from ``Cargo.toml`` via tomllib."""
    manifest_path = repo_root / "Cargo.toml"
    return parse_workspace_version(
        manifest_path.read_text(encoding="utf-8"), manifest_path
    )


def _require_non_empty_str(value: object, field: str, ctx: str) -> str:
    if not isinstance(value, str) or not value.strip():
        raise ValueError(f"{ctx} {field} must be non-empty string, got {value!r}")
    return value.strip()


def _require_non_neg_int(value: object, field: str, ctx: str) -> int:
    if not isinstance(value, int) or isinstance(value, bool) or value < 0:
        raise ValueError(f"{ctx} {field} must be non-negative int, got {value!r}")
    return value


def _require_non_empty_str_tuple(raw: object, field: str, ctx: str) -> tuple[str, ...]:
    if not isinstance(raw, list) or not raw:
        raise ValueError(f"{ctx} {field} must be a non-empty list of strings")
    out: list[str] = []
    for entry in cast(list[object], raw):
        if not isinstance(entry, str) or not entry.strip():
            raise ValueError(f"{ctx} {field} entries must be non-empty strings")
        out.append(entry.strip())
    return tuple(out)


def _parse_one_version_cap(item: object) -> VersionCap:
    if not isinstance(item, dict):
        raise ValueError(f"version_cap entry must be an object, got {item!r}")
    row = cast(dict[str, object], item)
    at_version = parse_semver(
        _require_non_empty_str(row.get("at_version"), "at_version", "version_cap")
    )
    scope = _require_non_empty_str(row.get("scope"), "scope", "version_cap")
    max_total = _require_non_neg_int(row.get("max_total"), "max_total", "version_cap")
    raw_rationale = row.get("reason")
    if raw_rationale is None:
        raw_rationale = row.get("rationale")
    rationale = _require_non_empty_str(raw_rationale, "reason", "version_cap")
    raw_retire = row.get("retire_at")
    retire_at: SemVer | None = None
    if raw_retire is not None:
        if not isinstance(raw_retire, str) or not raw_retire.strip():
            raise ValueError(
                f"version_cap retire_at must be non-empty string, got {raw_retire!r}"
            )
        retire_at = parse_semver(raw_retire)
        if retire_at < at_version:
            raise ValueError(
                f"version_cap retire_at (v{retire_at.format()}) must be >= "
                f"at_version (v{at_version.format()})"
            )
    return VersionCap(
        at_version=at_version,
        scope=CapScope(scope),
        max_total=max_total,
        rationale=rationale,
        retire_at=retire_at,
    )


def parse_version_caps(raw: object) -> tuple[VersionCap, ...]:
    """Parse a JSON array of version-cap entries into typed ``VersionCap`` records."""
    if raw is None:
        return ()
    if not isinstance(raw, list):
        raise ValueError("version_caps must be a JSON list")
    return tuple(_parse_one_version_cap(item) for item in cast(list[object], raw))


def _parse_one_feature_gate(item: object) -> FeatureGate:
    if not isinstance(item, dict):
        raise ValueError(f"feature_gate entry must be an object, got {item!r}")
    row = cast(dict[str, object], item)
    gate_id = _require_non_empty_str(row.get("id"), "id", "feature_gate")
    introduced = parse_semver(
        _require_non_empty_str(
            row.get("introduced_at"), "introduced_at", "feature_gate"
        )
    )
    promote = parse_semver(
        _require_non_empty_str(row.get("promote_at"), "promote_at", "feature_gate")
    )
    if promote < introduced:
        raise ValueError(
            f"feature_gate {gate_id!r} promote_at (v{promote.format()}) must be >= "
            f"introduced_at (v{introduced.format()})"
        )
    return FeatureGate(
        id=gate_id,
        introduced_at=introduced,
        promote_at=promote,
        description=_require_non_empty_str(
            row.get("description"), "description", "feature_gate"
        ),
        issue=_require_non_empty_str(row.get("issue"), "issue", "feature_gate"),
        paths=_require_non_empty_str_tuple(row.get("paths"), "paths", "feature_gate"),
    )


def parse_feature_gates(raw: object) -> tuple[FeatureGate, ...]:
    """Parse a JSON array of feature-gate entries into typed ``FeatureGate`` records."""
    if raw is None:
        return ()
    if not isinstance(raw, list):
        raise ValueError("feature_gates must be a JSON list")
    return tuple(_parse_one_feature_gate(item) for item in cast(list[object], raw))


def evaluate_version_caps(
    current_version: SemVer,
    caps: Sequence[VersionCap],
    counts_by_scope: Mapping[str, int],
) -> list[VersionCapViolation]:
    """Evaluate all caps active at ``current_version`` against ``counts_by_scope``."""
    violations: list[VersionCapViolation] = []
    for cap in caps:
        if current_version < cap.at_version:
            continue
        if cap.scope not in counts_by_scope:
            raise KeyError(
                f"version cap references unknown scope {cap.scope!r}; "
                f"available scopes: {sorted(counts_by_scope)}"
            )
        actual = counts_by_scope[cap.scope]
        if actual > cap.max_total:
            violations.append(
                VersionCapViolation(
                    current_version=current_version,
                    cap=cap,
                    actual=actual,
                )
            )
    return violations


def evaluate_stale_caps(
    current_version: SemVer,
    caps: Sequence[VersionCap],
    counts_by_scope: Mapping[str, int],
) -> list[StaleCapViolation]:
    """Flag zero-caps that hit 0 and reached ``retire_at`` for GC / promotion."""
    violations: list[StaleCapViolation] = []
    for cap in caps:
        if cap.retire_at is None or cap.max_total != 0:
            continue
        if current_version < cap.retire_at:
            continue
        if cap.scope not in counts_by_scope:
            raise KeyError(
                f"version cap references unknown scope {cap.scope!r}; "
                f"available scopes: {sorted(counts_by_scope)}"
            )
        actual = counts_by_scope[cap.scope]
        if actual == 0:
            violations.append(
                StaleCapViolation(
                    current_version=current_version,
                    cap=cap,
                    actual=actual,
                )
            )
    return violations


def evaluate_expired_gates(
    current_version: SemVer,
    gates: Sequence[FeatureGate],
) -> list[ExpiredGateViolation]:
    """Flag every ``FeatureGate`` whose ``promote_at`` deadline has arrived."""
    return [
        ExpiredGateViolation(current_version=current_version, gate=gate)
        for gate in gates
        if current_version >= gate.promote_at
    ]
