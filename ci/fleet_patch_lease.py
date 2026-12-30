#!/usr/bin/env python3
"""Emergency fleet-patch 48-hour sunset lease schema and validator (soldr#5465).

Emergency fleet-patched ``0.9.x+dell.*`` binaries are a temporary bridge
(<= 48h), never steady state. When an emergency fleet patch is active,
``ci/fleet-patch-lease.toml`` records:

    patch_version = "0.9.70+dell.1"
    issued_at = "2026-12-26T00:00:00Z"
    expires_at = "2026-12-28T00:00:00Z"
    tracking_issue = "forge-ci/soldr#5465"

When no emergency fleet patch is active, the file is absent (``INACTIVE``, OK).
When present, ``ci/local_gate.py --lane guards``, ``CB-6`` in
``ci/pipeline_health.py``, and ``ci/push_pipeline_guard.py`` fail loudly if the
lease is malformed, declares a window exceeding 48 hours, or has expired.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import re
import sys
import tomllib
from dataclasses import dataclass
from datetime import datetime, timedelta, timezone
from enum import Enum
from pathlib import Path
from typing import NamedTuple, cast

STDLIB_PYTHON_FLOOR = (3, 11)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"fleet_patch_lease.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_LEASE_PATH = ROOT / "ci" / "fleet-patch-lease.toml"
MAX_LEASE_HOURS = 48

_PATCH_VERSION_RE = re.compile(
    r"^[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?\+[0-9A-Za-z.-]+$"
)
_ISSUE_RE = re.compile(
    r"^(?:[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)?#[0-9]+$|^https://github\.com/\S+/issues/[0-9]+$"
)


class LeaseStatus(Enum):
    """Evaluated state of the optional emergency fleet-patch sunset lease."""

    INACTIVE = "inactive"
    ACTIVE_VALID = "active_valid"
    EXPIRED = "expired"
    DURATION_EXCEEDED = "duration_exceeded"
    INVALID = "invalid"


@dataclass(frozen=True)
class FleetPatchLease:
    """Typed schema for ``ci/fleet-patch-lease.toml``."""

    patch_version: str
    issued_at: datetime
    expires_at: datetime
    tracking_issue: str


@dataclass(frozen=True)
class ParsedLeaseFile:
    """Result of parsing raw TOML bytes into a ``FleetPatchLease``."""

    lease: FleetPatchLease | None
    parse_error: str | None


@dataclass(frozen=True)
class LeaseEvaluationInput:
    """Eagerly parsed inputs for pure 48-hour sunset lease evaluation."""

    present: bool
    lease: FleetPatchLease | None
    parse_error: str | None
    now: datetime


@dataclass(frozen=True)
class LeaseEvaluation:
    """Pure decision returned by :func:`evaluate_fleet_patch_lease`."""

    status: LeaseStatus
    lease: FleetPatchLease | None
    hours_remaining: float | None
    hours_overdue: float | None
    summary: str
    is_violation: bool


# stringly: edge
def parse_iso_utc(raw: str) -> datetime | None:
    text = raw.strip()
    if not text:
        return None
    try:
        parsed = datetime.fromisoformat(text.replace("Z", "+00:00"))
    except ValueError:
        return None
    if parsed.tzinfo is None:
        return parsed.replace(tzinfo=timezone.utc)
    return parsed.astimezone(timezone.utc)


# stringly: edge
def _extract_string(raw: object) -> str | None:
    if not isinstance(raw, str):
        return None
    cleaned = raw.strip()
    return cleaned if cleaned else None


# stringly: edge
def _extract_datetime(raw: object) -> datetime | None:
    if isinstance(raw, datetime):
        if raw.tzinfo is None:
            return raw.replace(tzinfo=timezone.utc)
        return raw.astimezone(timezone.utc)
    if isinstance(raw, str):
        return parse_iso_utc(raw)
    return None


# stringly: edge
def parse_fleet_patch_lease_toml(content: str) -> ParsedLeaseFile:
    """Parse ``ci/fleet-patch-lease.toml`` text into a typed ``ParsedLeaseFile``."""
    try:
        parsed_root = tomllib.loads(content)
    except tomllib.TOMLDecodeError as exc:
        return ParsedLeaseFile(lease=None, parse_error=f"malformed TOML: {exc}")
    nested = parsed_root.get("lease")
    table = cast(dict[str, object], nested) if isinstance(nested, dict) else parsed_root

    patch_version = _extract_string(table.get("patch_version"))
    if patch_version is None or _PATCH_VERSION_RE.fullmatch(patch_version) is None:
        return ParsedLeaseFile(
            lease=None,
            parse_error=(
                "patch_version must be a semver build-metadata string "
                "(e.g. '0.9.70+dell.1')"
            ),
        )
    issued_at = _extract_datetime(table.get("issued_at"))
    if issued_at is None:
        return ParsedLeaseFile(
            lease=None, parse_error="issued_at must be an ISO-8601 UTC timestamp"
        )
    expires_at = _extract_datetime(table.get("expires_at"))
    if expires_at is None:
        return ParsedLeaseFile(
            lease=None, parse_error="expires_at must be an ISO-8601 UTC timestamp"
        )
    tracking_issue = _extract_string(table.get("tracking_issue"))
    if tracking_issue is None or _ISSUE_RE.fullmatch(tracking_issue) is None:
        return ParsedLeaseFile(
            lease=None,
            parse_error=(
                "tracking_issue must name a GitHub issue "
                "(e.g. 'forge-ci/soldr#5465' or '#5465')"
            ),
        )
    return ParsedLeaseFile(
        lease=FleetPatchLease(
            patch_version=patch_version,
            issued_at=issued_at,
            expires_at=expires_at,
            tracking_issue=tracking_issue,
        ),
        parse_error=None,
    )


def load_lease_input(
    path: Path = DEFAULT_LEASE_PATH,
    *,
    now: datetime | None = None,
) -> LeaseEvaluationInput:
    """Eagerly read and parse ``ci/fleet-patch-lease.toml`` into a frozen input."""
    current = now if now is not None else datetime.now(timezone.utc)
    if not path.exists():
        return LeaseEvaluationInput(
            present=False, lease=None, parse_error=None, now=current
        )
    try:
        content = path.read_text(encoding="utf-8")
    except OSError as exc:
        return LeaseEvaluationInput(
            present=True,
            lease=None,
            parse_error=f"unable to read {path}: {exc}",
            now=current,
        )
    parsed = parse_fleet_patch_lease_toml(content)
    return LeaseEvaluationInput(
        present=True,
        lease=parsed.lease,
        parse_error=parsed.parse_error,
        now=current,
    )


def evaluate_fleet_patch_lease(inp: LeaseEvaluationInput) -> LeaseEvaluation:
    """Pure 48-hour sunset enforcement over an eagerly parsed ``LeaseEvaluationInput``."""
    if not inp.present:
        return LeaseEvaluation(
            status=LeaseStatus.INACTIVE,
            lease=None,
            hours_remaining=None,
            hours_overdue=None,
            summary="no active ci/fleet-patch-lease.toml emergency override",
            is_violation=False,
        )
    if inp.parse_error is not None or inp.lease is None:
        detail = inp.parse_error or "missing parsed lease payload"
        return LeaseEvaluation(
            status=LeaseStatus.INVALID,
            lease=None,
            hours_remaining=None,
            hours_overdue=None,
            summary=f"ci/fleet-patch-lease.toml is invalid: {detail}",
            is_violation=True,
        )
    lease = inp.lease
    window = lease.expires_at - lease.issued_at
    max_window = timedelta(hours=MAX_LEASE_HOURS)
    if window <= timedelta(0) or window > max_window:
        window_hours = window.total_seconds() / 3600.0
        return LeaseEvaluation(
            status=LeaseStatus.DURATION_EXCEEDED,
            lease=lease,
            hours_remaining=None,
            hours_overdue=None,
            summary=(
                f"fleet-patch lease {lease.patch_version} ({lease.tracking_issue}) "
                f"declares invalid {window_hours:.1f}h window (must be 0 < h <= {MAX_LEASE_HOURS}h)"
            ),
            is_violation=True,
        )
    remaining = lease.expires_at - inp.now
    if remaining <= timedelta(0):
        overdue_hours = abs(remaining.total_seconds()) / 3600.0
        return LeaseEvaluation(
            status=LeaseStatus.EXPIRED,
            lease=lease,
            hours_remaining=0.0,
            hours_overdue=overdue_hours,
            summary=(
                f"fleet-patch lease {lease.patch_version} ({lease.tracking_issue}) "
                f"EXPIRED {overdue_hours:.1f}h ago (48h sunset exceeded; cut a real release "
                "and remove ci/fleet-patch-lease.toml)"
            ),
            is_violation=True,
        )
    remaining_hours = remaining.total_seconds() / 3600.0
    return LeaseEvaluation(
        status=LeaseStatus.ACTIVE_VALID,
        lease=lease,
        hours_remaining=remaining_hours,
        hours_overdue=None,
        summary=(
            f"active fleet-patch lease {lease.patch_version} ({lease.tracking_issue}): "
            f"{remaining_hours:.1f}h remaining before 48h sunset"
        ),
        is_violation=False,
    )


class _CliArgs(NamedTuple):
    lease_file: Path
    now: str


def parse_cli_args(parser: argparse.ArgumentParser, argv: list[str] | None) -> _CliArgs:
    raw = parser.parse_args(argv)
    return _CliArgs(lease_file=raw.lease_file, now=raw.now)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument(
        "--lease-file",
        type=Path,
        default=DEFAULT_LEASE_PATH,
        help="path to ci/fleet-patch-lease.toml",
    )
    parser.add_argument(
        "--now",
        default="",
        help="override current UTC time (ISO-8601, for deterministic testing)",
    )
    args = parse_cli_args(parser, argv)
    now: datetime | None = None
    if args.now.strip():
        now = parse_iso_utc(args.now)
        if now is None:
            print(
                f"fleet-patch-lease: invalid --now timestamp: {args.now!r}",
                file=sys.stderr,
            )
            return 2
    lease_input = load_lease_input(args.lease_file, now=now)
    result = evaluate_fleet_patch_lease(lease_input)
    stream = sys.stderr if result.is_violation else sys.stdout
    print(f"fleet-patch-lease: {result.summary}", file=stream)
    return 1 if result.is_violation else 0


if __name__ == "__main__":
    raise SystemExit(main())
