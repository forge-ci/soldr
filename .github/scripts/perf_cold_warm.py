#!/usr/bin/env python3
"""Typed session telemetry, cache-close, and report verification for perf-cold-warm.

Replaces error-swallowing shell snippets (`2>/dev/null || echo '{}'`,
`.stats.hit_rate // 0`) and divergent relative output paths in
`.github/workflows/perf-cold-warm.yml` (soldr#5457).

Responsibilities:
- `capture-session`: run `soldr session-end --json` without discarding stderr,
  distinguish `measured`, `measured_zero`, `unavailable`, and `malformed`
  results, write `<report-dir>/session-end.json`, and avoid diagnosing a cache
  regression from absent or malformed telemetry.
- `flush-shutdown`: run `soldr cache flush --json` and `soldr cache shutdown
  --shutdown-timeout-seconds N --json`, write `flush.json` and `shutdown.json`
  under the canonical `<report-dir>`, preserve bounded sanitized stderr, and
  keep evidence collection independent of a prior build failure.
- `verify-reports`: check every expected session/flush/shutdown report and
  zccache log under canonical producer/consumer roots, detect workspace path
  divergence, name every missing file explicitly, and write
  `<report-dir>/artifact-inventory.json`.
- `emit-summary`: render the cold/warm markdown summary with explicit
  telemetry status and artifact inventory to `$GITHUB_STEP_SUMMARY`.
"""

# pyright: strict

from __future__ import annotations

import argparse
import asyncio
import json
import math
import re
import sys
from collections.abc import Mapping
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import NamedTuple, cast

STDLIB_PYTHON_FLOOR = (3, 10)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"perf_cold_warm.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (_REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncSoldrClient,
    AsyncSoldrError,
    AsyncSoldrOptions,
    SoldrCacheAction,
    SoldrCacheActionRequest,
    SoldrCliRequest,
    SoldrSessionEndJsonRequest,
)

import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

MAX_EXCERPT_CHARS = 400
SESSION_REPORT_NAME = "session-end.json"
FLUSH_REPORT_NAME = "flush.json"
SHUTDOWN_REPORT_NAME = "shutdown.json"
INVENTORY_REPORT_NAME = "artifact-inventory.json"
ZCCACHE_LOG_NAMES: tuple[str, ...] = (
    "last-session.log",
    "last-session.jsonl",
    "last-session-stats.json",
)

_ANSI_ESCAPE_RE = re.compile(r"\x1b\[[0-9;?]*[A-Za-z]")
_URL_CREDENTIALS_RE = re.compile(r"(https?://)([^/\s@]+)@")
_GITHUB_TOKEN_RE = re.compile(
    r"\b(?:gh[pousr]_[A-Za-z0-9_]+|github_pat_[A-Za-z0-9_]+)\b"
)
_AUTH_HEADER_RE = re.compile(
    r"(?i)\b(authorization:\s*(?:bearer|basic)\s+|bearer\s+)(\S+)"
)
_CONTROL_CHAR_RE = re.compile(r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]")


class JsonObject(dict[str, object]):
    """Decoded JSON object at the wire boundary (PY-002)."""


class BenchPhase(Enum):
    COLD = "cold"
    WARM = "warm"


class BuildOutcome(Enum):
    SUCCESS = "success"
    FAILURE = "failure"
    CANCELLED = "cancelled"
    SKIPPED = "skipped"
    UNKNOWN = "unknown"


class SessionStatsStatus(Enum):
    MEASURED = "measured"
    MEASURED_ZERO = "measured_zero"
    UNAVAILABLE = "unavailable"
    MALFORMED = "malformed"


class CacheCloseStatus(Enum):
    OK = "ok"
    FAILED = "failed"


class ArtifactCategory(Enum):
    SESSION = "session"
    FLUSH = "flush"
    SHUTDOWN = "shutdown"
    CACHE_LOG = "cache_log"


class ArtifactPresence(Enum):
    PRESENT = "present"
    EMPTY = "empty"
    MISSING = "missing"
    MISSING_DIVERGED = "missing_diverged"


class InventoryCompleteness(Enum):
    COMPLETE = "complete"
    PARTIAL = "partial"
    EMPTY = "empty"


@dataclass(frozen=True)
class SessionStatsResult:
    status: SessionStatsStatus
    hits: int | None
    misses: int | None
    hit_rate: float | None
    returncode: int | None
    stderr_excerpt: str
    stdout_excerpt: str
    diagnostic: str
    raw_json: str | None


@dataclass(frozen=True)
class CommandReport:
    label: str
    command: tuple[str, ...]
    output_path: Path
    status: CacheCloseStatus
    returncode: int | None
    stderr_excerpt: str
    stdout_excerpt: str
    diagnostic: str


@dataclass(frozen=True)
class ExpectedArtifact:
    label: str
    category: ArtifactCategory
    expected_path: Path
    fallback_name: str | None


@dataclass(frozen=True)
class ArtifactCheck:
    label: str
    category: ArtifactCategory
    expected_path: Path
    presence: ArtifactPresence
    size_bytes: int
    diverged_path: Path | None
    detail: str


@dataclass(frozen=True)
class ArtifactInventory:
    phase: BenchPhase
    report_dir: Path
    cache_root: Path
    completeness: InventoryCompleteness
    checks: tuple[ArtifactCheck, ...]
    present_labels: tuple[str, ...]
    missing_labels: tuple[str, ...]
    diagnostic: str


# stringly: edge
def wire_value(
    member: BenchPhase
    | BuildOutcome
    | SessionStatsStatus
    | CacheCloseStatus
    | ArtifactCategory
    | ArtifactPresence
    | InventoryCompleteness,
) -> str:
    return member.value


def parse_bench_phase(raw: str) -> BenchPhase:
    for member in BenchPhase:
        if member.value == raw:
            return member
    raise ValueError(f"unknown perf-cold-warm phase: {raw!r}")


def parse_build_outcome(raw: str | None) -> BuildOutcome:
    cleaned = (raw or "").strip().lower()
    for member in BuildOutcome:
        if member.value == cleaned:
            return member
    return BuildOutcome.UNKNOWN


def parse_session_stats_status(raw: str) -> SessionStatsStatus:
    for member in SessionStatsStatus:
        if member.value == raw:
            return member
    return SessionStatsStatus.MALFORMED


def parse_artifact_category(raw: str) -> ArtifactCategory:
    for member in ArtifactCategory:
        if member.value == raw:
            return member
    return ArtifactCategory.CACHE_LOG


def parse_artifact_presence(raw: str) -> ArtifactPresence:
    for member in ArtifactPresence:
        if member.value == raw:
            return member
    return ArtifactPresence.MISSING


def parse_inventory_completeness(raw: str) -> InventoryCompleteness:
    for member in InventoryCompleteness:
        if member.value == raw:
            return member
    return InventoryCompleteness.EMPTY


def sanitize_excerpt(raw: str | None, *, max_chars: int = MAX_EXCERPT_CHARS) -> str:
    """Redact credentials, strip control codes, and bound text length."""
    if not raw:
        return "<empty>"
    cleaned = _ANSI_ESCAPE_RE.sub("", raw)
    cleaned = _URL_CREDENTIALS_RE.sub(r"\1***@", cleaned)
    cleaned = _GITHUB_TOKEN_RE.sub("***", cleaned)
    cleaned = _AUTH_HEADER_RE.sub(r"\1***", cleaned)
    cleaned = _CONTROL_CHAR_RE.sub("", cleaned)
    lines = [" ".join(line.split()) for line in cleaned.splitlines()]
    compact = " | ".join(line for line in lines if line)
    if not compact:
        return "<empty>"
    if max_chars > 0 and len(compact) > max_chars:
        omitted = len(compact) - max_chars
        return f"{compact[:max_chars].rstrip()} ... [truncated {omitted} chars]"
    return compact


def _write_github_outputs(pairs: Mapping[str, str]) -> None:
    out_path = _env.get(EnvKey.GITHUB_OUTPUT)
    if not out_path:
        return
    with open(out_path, "a", encoding="utf-8") as fh:
        for key, value in pairs.items():
            single_line = " ".join(value.splitlines()).strip()
            fh.write(f"{key}={single_line}\n")


def _append_step_summary(markdown: str) -> None:
    summary_path = _env.get(EnvKey.GITHUB_STEP_SUMMARY)
    if not summary_path:
        print(markdown)
        return
    with open(summary_path, "a", encoding="utf-8") as fh:
        fh.write(markdown)
        if not markdown.endswith("\n"):
            fh.write("\n")


def _is_nonneg_int(value: object) -> bool:
    return isinstance(value, int) and not isinstance(value, bool) and value >= 0


def _as_valid_hit_rate(value: object) -> float | None:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    rate = float(value)
    if not math.isfinite(rate) or rate < 0.0 or rate > 1.0:
        return None
    return rate


def _unavailable_session(
    returncode: int | None,
    stderr_excerpt: str,
    stdout_excerpt: str,
    diagnostic: str,
) -> SessionStatsResult:
    return SessionStatsResult(
        status=SessionStatsStatus.UNAVAILABLE,
        hits=None,
        misses=None,
        hit_rate=None,
        returncode=returncode,
        stderr_excerpt=stderr_excerpt,
        stdout_excerpt=stdout_excerpt,
        diagnostic=diagnostic,
        raw_json=None,
    )


def _malformed_session(
    stderr_excerpt: str,
    stdout_excerpt: str,
    diagnostic: str,
) -> SessionStatsResult:
    return SessionStatsResult(
        status=SessionStatsStatus.MALFORMED,
        hits=None,
        misses=None,
        hit_rate=None,
        returncode=0,
        stderr_excerpt=stderr_excerpt,
        stdout_excerpt=stdout_excerpt,
        diagnostic=diagnostic,
        raw_json=None,
    )


def _parse_diagnostic_envelope(
    payload: JsonObject,
) -> SessionStatsResult:
    status_raw = str(payload.get("status", ""))
    status = parse_session_stats_status(status_raw)
    rc_val = payload.get("returncode")
    return SessionStatsResult(
        status=status,
        hits=None,
        misses=None,
        hit_rate=None,
        returncode=rc_val if isinstance(rc_val, int) else None,
        stderr_excerpt=str(payload.get("stderr_excerpt", "<empty>")),
        stdout_excerpt=str(payload.get("stdout_excerpt", "<empty>")),
        diagnostic=str(payload.get("diagnostic", "session telemetry unavailable")),
        raw_json=None,
    )


def parse_stats_object(
    stats: JsonObject,
    stdout_text: str,
    stderr_excerpt: str,
    stdout_excerpt: str,
) -> SessionStatsResult:
    """Validate numeric `hits`, `misses`, and `hit_rate` inside `stats`."""
    raw_hits = stats.get("hits")
    raw_misses = stats.get("misses")
    raw_rate = stats.get("hit_rate")

    invalid_fields: list[str] = []
    if not _is_nonneg_int(raw_hits):
        invalid_fields.append(f"hits={raw_hits!r}")
    if not _is_nonneg_int(raw_misses):
        invalid_fields.append(f"misses={raw_misses!r}")
    hit_rate = _as_valid_hit_rate(raw_rate)
    if hit_rate is None:
        invalid_fields.append(f"hit_rate={raw_rate!r}")

    if invalid_fields:
        return _malformed_session(
            stderr_excerpt,
            stdout_excerpt,
            "soldr session-end --json stats contained invalid or missing "
            f"fields ({', '.join(invalid_fields)}); malformed telemetry — "
            "do not treat as a measured 0% cache hit rate.",
        )

    hits = cast(int, raw_hits)
    misses = cast(int, raw_misses)
    assert hit_rate is not None

    if (hits > 0 and hit_rate == 0.0) or (hits == 0 and misses > 0 and hit_rate > 0.0):
        return _malformed_session(
            stderr_excerpt,
            stdout_excerpt,
            "soldr session-end --json stats are internally inconsistent "
            f"(hits={hits}, misses={misses}, hit_rate={hit_rate}); "
            "malformed telemetry — do not treat as a valid measurement.",
        )

    if hit_rate == 0.0:
        zero_detail = (
            f"measured 0.0% cache hit rate ({hits} hits / {misses} misses)"
            if misses > 0
            else "measured 0.0% cache hit rate (0 hits / 0 misses; no cacheable compilations recorded)"
        )
        return SessionStatsResult(
            status=SessionStatsStatus.MEASURED_ZERO,
            hits=hits,
            misses=misses,
            hit_rate=hit_rate,
            returncode=0,
            stderr_excerpt=stderr_excerpt,
            stdout_excerpt=stdout_excerpt,
            diagnostic=zero_detail,
            raw_json=stdout_text.strip(),
        )

    return SessionStatsResult(
        status=SessionStatsStatus.MEASURED,
        hits=hits,
        misses=misses,
        hit_rate=hit_rate,
        returncode=0,
        stderr_excerpt=stderr_excerpt,
        stdout_excerpt=stdout_excerpt,
        diagnostic=(
            f"measured {hit_rate * 100.0:.1f}% cache hit rate "
            f"({hits} hits / {misses} misses)"
        ),
        raw_json=stdout_text.strip(),
    )


def parse_session_payload(
    decoded: object,
    stdout_text: str,
    stderr_excerpt: str,
    stdout_excerpt: str,
) -> SessionStatsResult:
    """Classify a decoded JSON value emitted by `soldr session-end --json`."""
    if not isinstance(decoded, dict):
        return _malformed_session(
            stderr_excerpt,
            stdout_excerpt,
            "soldr session-end --json emitted a non-object JSON payload "
            f"({type(decoded).__name__}); malformed telemetry — do not "
            "treat as a measured 0% cache hit rate.",
        )

    payload = JsonObject(cast(dict[str, object], decoded))
    if payload.get("perf_cold_warm_diagnostic") is True:
        return _parse_diagnostic_envelope(payload)

    if payload.get("already_ended") is True and payload.get("stats") is None:
        return _unavailable_session(
            0,
            stderr_excerpt,
            stdout_excerpt,
            "soldr session-end --json reported already_ended=true with "
            "null stats; absent telemetry — do not diagnose a cache "
            "regression from missing session stats.",
        )

    if "stats" in payload and payload.get("stats") is None:
        return _unavailable_session(
            0,
            stderr_excerpt,
            stdout_excerpt,
            "soldr session-end --json returned stats=null (daemon "
            "unreachable or no session baseline); absent telemetry — do "
            "not diagnose a cache regression from missing session stats.",
        )

    raw_stats = payload.get("stats")
    if not isinstance(raw_stats, dict):
        return _malformed_session(
            stderr_excerpt,
            stdout_excerpt,
            "soldr session-end --json payload is missing an object `stats` "
            f"field (stdout={stdout_excerpt}); malformed telemetry — do "
            "not treat as a measured 0% cache hit rate.",
        )

    return parse_stats_object(
        JsonObject(cast(dict[str, object], raw_stats)),
        stdout_text,
        stderr_excerpt,
        stdout_excerpt,
    )


def parse_session_end_result(
    returncode: int | None, stdout: str | None, stderr: str | None
) -> SessionStatsResult:
    """Classify `soldr session-end --json` output into a typed telemetry result."""
    stdout_text = stdout or ""
    stderr_excerpt = sanitize_excerpt(stderr)
    stdout_excerpt = sanitize_excerpt(stdout_text)

    if returncode is None:
        return _unavailable_session(
            None,
            stderr_excerpt,
            stdout_excerpt,
            "soldr session-end --json could not be executed "
            f"({stderr_excerpt}); absent telemetry — do not diagnose a "
            "cache regression from missing session stats.",
        )

    if returncode != 0:
        stdout_note = (
            "empty stdout" if not stdout_text.strip() else f"stdout={stdout_excerpt}"
        )
        return _unavailable_session(
            returncode,
            stderr_excerpt,
            stdout_excerpt,
            f"soldr session-end --json exited {returncode} ({stdout_note}; "
            f"stderr={stderr_excerpt}); absent telemetry — do not diagnose "
            "a cache regression from missing session stats.",
        )

    if not stdout_text.strip():
        return _unavailable_session(
            0,
            stderr_excerpt,
            stdout_excerpt,
            "soldr session-end --json exited 0 with empty stdout "
            f"(stderr={stderr_excerpt}); absent telemetry — do not diagnose "
            "a cache regression from missing session stats.",
        )

    try:
        decoded: object = json.loads(stdout_text)
    except json.JSONDecodeError as exc:
        return _malformed_session(
            stderr_excerpt,
            stdout_excerpt,
            f"soldr session-end --json emitted invalid JSON ({exc.msg} at "
            f"col {exc.colno}; stdout={stdout_excerpt}); malformed telemetry "
            "— do not treat as a measured 0% cache hit rate.",
        )

    return parse_session_payload(decoded, stdout_text, stderr_excerpt, stdout_excerpt)


# stringly: edge
def _session_diagnostic_json(
    result: SessionStatsResult, command: tuple[str, ...]
) -> str:
    return (
        json.dumps(
            {
                "perf_cold_warm_diagnostic": True,
                "status": wire_value(result.status),
                "command": list(command),
                "returncode": result.returncode,
                "stderr_excerpt": result.stderr_excerpt,
                "stdout_excerpt": result.stdout_excerpt,
                "diagnostic": result.diagnostic,
            },
            indent=2,
            sort_keys=True,
        )
        + "\n"
    )


def capture_session_stats(
    report_dir: Path, *, soldr_bin: str = "soldr"
) -> SessionStatsResult:
    """Run `soldr session-end --json`, persist `session-end.json`, and emit outputs."""
    resolved_dir = report_dir.resolve()
    resolved_dir.mkdir(parents=True, exist_ok=True)
    report_path = resolved_dir / SESSION_REPORT_NAME
    client = AsyncSoldrClient(AsyncSoldrOptions(program=soldr_bin))
    request = SoldrSessionEndJsonRequest()
    command = client.manifest.render(request).argv
    try:
        proc = asyncio.run(client.execute(request, check=False))
        result = parse_session_end_result(proc.returncode, proc.stdout, proc.stderr)
    except (OSError, AsyncSoldrError) as exc:
        result = parse_session_end_result(None, "", str(exc))

    if result.raw_json is not None:
        report_path.write_text(result.raw_json + "\n", encoding="utf-8")
    else:
        report_path.write_text(
            _session_diagnostic_json(result, command), encoding="utf-8"
        )

    status_text = wire_value(result.status)
    hits_text = str(result.hits) if result.hits is not None else status_text
    misses_text = str(result.misses) if result.misses is not None else status_text
    rate_text = str(result.hit_rate) if result.hit_rate is not None else status_text

    _write_github_outputs(
        {
            "status": status_text,
            "hits": hits_text,
            "misses": misses_text,
            "hit_rate": rate_text,
            "diagnostic": result.diagnostic,
            "report_path": str(report_path),
        }
    )

    if result.status is SessionStatsStatus.UNAVAILABLE:
        print(
            f"::warning::warm-build session telemetry unavailable: {result.diagnostic}"
        )
    elif result.status is SessionStatsStatus.MALFORMED:
        print(f"::warning::warm-build session telemetry malformed: {result.diagnostic}")
    elif result.status is SessionStatsStatus.MEASURED_ZERO:
        print(f"::warning::warm-build cache hit rate is {result.diagnostic}")
    else:
        print(f"warm-build session telemetry: {result.diagnostic}")

    if result.stderr_excerpt != "<empty>":
        print(
            f"soldr session-end stderr: {result.stderr_excerpt}",
            file=sys.stderr,
        )

    return result


# stringly: edge
def _command_report_json(report: CommandReport) -> str:
    return (
        json.dumps(
            {
                "perf_cold_warm_diagnostic": True,
                "label": report.label,
                "status": wire_value(report.status),
                "command": list(report.command),
                "returncode": report.returncode,
                "stderr_excerpt": report.stderr_excerpt,
                "stdout_excerpt": report.stdout_excerpt,
                "diagnostic": report.diagnostic,
            },
            indent=2,
            sort_keys=True,
        )
        + "\n"
    )


def _run_json_command_report(
    label: str,
    client: AsyncSoldrClient,
    request: SoldrCliRequest,
    output_path: Path,
) -> CommandReport:
    output_path.parent.mkdir(parents=True, exist_ok=True)
    command = client.manifest.render(request).argv
    try:
        proc = asyncio.run(client.execute(request, check=False))
        rc: int | None = proc.returncode
        stdout, stderr = proc.stdout, proc.stderr
    except (OSError, AsyncSoldrError) as exc:
        rc, stdout, stderr = None, "", str(exc)

    stderr_excerpt = sanitize_excerpt(stderr)
    stdout_excerpt = sanitize_excerpt(stdout)
    valid_json = False
    if rc == 0 and stdout.strip():
        try:
            json.loads(stdout)
            valid_json = True
        except json.JSONDecodeError:
            valid_json = False

    if rc == 0 and valid_json:
        output_path.write_text(stdout.strip() + "\n", encoding="utf-8")
        report = CommandReport(
            label=label,
            command=command,
            output_path=output_path,
            status=CacheCloseStatus.OK,
            returncode=0,
            stderr_excerpt=stderr_excerpt,
            stdout_excerpt=stdout_excerpt,
            diagnostic=f"{label} succeeded -> {output_path}",
        )
    else:
        if rc is None:
            diag = f"{label} could not be invoked ({stderr_excerpt})"
        elif rc != 0:
            diag = f"{label} exited {rc} (stderr={stderr_excerpt})"
        else:
            diag = f"{label} exited 0 with non-JSON/empty stdout ({stdout_excerpt})"
        report = CommandReport(
            label=label,
            command=command,
            output_path=output_path,
            status=CacheCloseStatus.FAILED,
            returncode=rc,
            stderr_excerpt=stderr_excerpt,
            stdout_excerpt=stdout_excerpt,
            diagnostic=diag,
        )
        output_path.write_text(_command_report_json(report), encoding="utf-8")

    print(report.diagnostic)
    if stderr_excerpt != "<empty>":
        print(f"{label} stderr: {stderr_excerpt}", file=sys.stderr)
    return report


def run_flush_and_shutdown(
    phase: BenchPhase,
    report_dir: Path,
    build_outcome: BuildOutcome,
    *,
    shutdown_timeout_seconds: int = 60,
    soldr_bin: str = "soldr",
) -> int:
    """Flush and shut down soldr cache, writing canonical reports under `report_dir`."""
    resolved_dir = report_dir.resolve()
    resolved_dir.mkdir(parents=True, exist_ok=True)
    client = AsyncSoldrClient(AsyncSoldrOptions(program=soldr_bin))

    flush_report = _run_json_command_report(
        f"{wire_value(phase)} soldr cache flush",
        client,
        SoldrCacheActionRequest(action=SoldrCacheAction.FLUSH, json_output=True),
        resolved_dir / FLUSH_REPORT_NAME,
    )
    if flush_report.status is CacheCloseStatus.FAILED:
        print(f"::warning::{flush_report.diagnostic}")

    shutdown_report = _run_json_command_report(
        f"{wire_value(phase)} soldr cache shutdown",
        client,
        SoldrCacheActionRequest(
            action=SoldrCacheAction.SHUTDOWN,
            shutdown_timeout_seconds=shutdown_timeout_seconds,
            json_output=True,
        ),
        resolved_dir / SHUTDOWN_REPORT_NAME,
    )

    _write_github_outputs(
        {
            "flush_status": wire_value(flush_report.status),
            "shutdown_status": wire_value(shutdown_report.status),
            "flush_path": str(flush_report.output_path),
            "shutdown_path": str(shutdown_report.output_path),
        }
    )

    if shutdown_report.status is CacheCloseStatus.FAILED:
        if build_outcome is BuildOutcome.SUCCESS:
            print(f"::error::{shutdown_report.diagnostic}")
            return 1
        print(
            "::warning::cache shutdown failed after non-success build outcome "
            f"({wire_value(build_outcome)}); keeping evidence collection "
            f"independent of build verdict: {shutdown_report.diagnostic}"
        )
    return 0


def expected_artifacts(
    phase: BenchPhase, report_dir: Path, cache_root: Path
) -> tuple[ExpectedArtifact, ...]:
    """Canonical expected report and log paths shared by producer and verifier."""
    resolved_report = report_dir.resolve()
    resolved_logs = (cache_root / "cache" / "zccache" / "logs").resolve()
    items: list[ExpectedArtifact] = []
    if phase is BenchPhase.WARM:
        items.append(
            ExpectedArtifact(
                label=SESSION_REPORT_NAME,
                category=ArtifactCategory.SESSION,
                expected_path=resolved_report / SESSION_REPORT_NAME,
                fallback_name=SESSION_REPORT_NAME,
            )
        )
    items.extend(
        (
            ExpectedArtifact(
                label=FLUSH_REPORT_NAME,
                category=ArtifactCategory.FLUSH,
                expected_path=resolved_report / FLUSH_REPORT_NAME,
                fallback_name=FLUSH_REPORT_NAME,
            ),
            ExpectedArtifact(
                label=SHUTDOWN_REPORT_NAME,
                category=ArtifactCategory.SHUTDOWN,
                expected_path=resolved_report / SHUTDOWN_REPORT_NAME,
                fallback_name=SHUTDOWN_REPORT_NAME,
            ),
        )
    )
    for log_name in ZCCACHE_LOG_NAMES:
        items.append(
            ExpectedArtifact(
                label=log_name,
                category=ArtifactCategory.CACHE_LOG,
                expected_path=resolved_logs / log_name,
                fallback_name=None,
            )
        )
    return tuple(items)


# stringly: edge
def _inventory_to_json(inventory: ArtifactInventory) -> str:
    return (
        json.dumps(
            {
                "phase": wire_value(inventory.phase),
                "report_dir": str(inventory.report_dir),
                "cache_root": str(inventory.cache_root),
                "completeness": wire_value(inventory.completeness),
                "present_labels": list(inventory.present_labels),
                "missing_labels": list(inventory.missing_labels),
                "diagnostic": inventory.diagnostic,
                "checks": [
                    {
                        "label": item.label,
                        "category": wire_value(item.category),
                        "expected_path": str(item.expected_path),
                        "presence": wire_value(item.presence),
                        "size_bytes": item.size_bytes,
                        "diverged_path": (
                            str(item.diverged_path)
                            if item.diverged_path is not None
                            else None
                        ),
                        "detail": item.detail,
                    }
                    for item in inventory.checks
                ],
            },
            indent=2,
            sort_keys=True,
        )
        + "\n"
    )


def parse_inventory_file(path: Path) -> ArtifactInventory | None:
    """Load an `artifact-inventory.json` file back into typed dataclasses."""
    if not path.is_file():
        return None
    try:
        decoded: object = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return None
    if not isinstance(decoded, dict):
        return None
    doc = cast(dict[str, object], decoded)
    raw_checks = doc.get("checks")
    checks: list[ArtifactCheck] = []
    if isinstance(raw_checks, list):
        for entry in cast(list[object], raw_checks):
            if not isinstance(entry, dict):
                continue
            item = cast(dict[str, object], entry)
            raw_div = item.get("diverged_path")
            size_raw = item.get("size_bytes")
            checks.append(
                ArtifactCheck(
                    label=str(item.get("label", "")),
                    category=parse_artifact_category(str(item.get("category", ""))),
                    expected_path=Path(str(item.get("expected_path", ""))),
                    presence=parse_artifact_presence(str(item.get("presence", ""))),
                    size_bytes=size_raw if isinstance(size_raw, int) else 0,
                    diverged_path=Path(str(raw_div))
                    if isinstance(raw_div, str) and raw_div
                    else None,
                    detail=str(item.get("detail", "")),
                )
            )
    present = tuple(
        item.label for item in checks if item.presence is ArtifactPresence.PRESENT
    )
    missing = tuple(
        item.label for item in checks if item.presence is not ArtifactPresence.PRESENT
    )
    try:
        phase = parse_bench_phase(str(doc.get("phase", "warm")))
    except ValueError:
        phase = BenchPhase.WARM
    return ArtifactInventory(
        phase=phase,
        report_dir=Path(str(doc.get("report_dir", ""))),
        cache_root=Path(str(doc.get("cache_root", ""))),
        completeness=parse_inventory_completeness(str(doc.get("completeness", ""))),
        checks=tuple(checks),
        present_labels=present,
        missing_labels=missing,
        diagnostic=str(doc.get("diagnostic", "")),
    )


def _check_single_artifact(
    spec: ExpectedArtifact,
    resolved_report: Path,
    resolved_workspace: Path | None,
) -> ArtifactCheck:
    if spec.expected_path.is_file():
        size = spec.expected_path.stat().st_size
        if size > 0:
            return ArtifactCheck(
                label=spec.label,
                category=spec.category,
                expected_path=spec.expected_path,
                presence=ArtifactPresence.PRESENT,
                size_bytes=size,
                diverged_path=None,
                detail=f"present ({size} bytes)",
            )
        return ArtifactCheck(
            label=spec.label,
            category=spec.category,
            expected_path=spec.expected_path,
            presence=ArtifactPresence.EMPTY,
            size_bytes=0,
            diverged_path=None,
            detail=f"empty (0 bytes) at {spec.expected_path}",
        )

    if (
        spec.fallback_name is not None
        and resolved_workspace is not None
        and resolved_workspace != resolved_report
    ):
        candidate = resolved_workspace / spec.fallback_name
        if candidate.is_file():
            return ArtifactCheck(
                label=spec.label,
                category=spec.category,
                expected_path=spec.expected_path,
                presence=ArtifactPresence.MISSING_DIVERGED,
                size_bytes=0,
                diverged_path=candidate,
                detail=(
                    f"missing at {spec.expected_path} (diverged: found stray "
                    f"file at {candidate})"
                ),
            )

    return ArtifactCheck(
        label=spec.label,
        category=spec.category,
        expected_path=spec.expected_path,
        presence=ArtifactPresence.MISSING,
        size_bytes=0,
        diverged_path=None,
        detail=f"missing at {spec.expected_path}",
    )


@dataclass(frozen=True)
class InventorySummary:
    completeness: InventoryCompleteness
    diagnostic: str


def _summarize_inventory(
    phase: BenchPhase,
    checks: tuple[ArtifactCheck, ...],
    present: tuple[str, ...],
    missing: tuple[str, ...],
) -> InventorySummary:
    if not missing:
        return InventorySummary(
            completeness=InventoryCompleteness.COMPLETE,
            diagnostic=(
                f"{wire_value(phase)} artifact inventory complete: "
                f"{len(present)}/{len(checks)} expected reports/logs present."
            ),
        )
    if not present:
        return InventorySummary(
            completeness=InventoryCompleteness.EMPTY,
            diagnostic=(
                f"{wire_value(phase)} artifact inventory empty: 0/{len(checks)} "
                f"present; missing: {', '.join(missing)}."
            ),
        )
    diverged_notes = [
        f"{item.label} -> {item.diverged_path}"
        for item in checks
        if item.presence is ArtifactPresence.MISSING_DIVERGED
        and item.diverged_path is not None
    ]
    div_suffix = (
        f" (path diverged: {'; '.join(diverged_notes)})" if diverged_notes else ""
    )
    return InventorySummary(
        completeness=InventoryCompleteness.PARTIAL,
        diagnostic=(
            f"{wire_value(phase)} artifact inventory partial: "
            f"{len(present)}/{len(checks)} present ({', '.join(present)}); "
            f"missing: {', '.join(missing)}{div_suffix}."
        ),
    )


def verify_reports(
    phase: BenchPhase,
    report_dir: Path,
    cache_root: Path,
    *,
    workspace_dir: Path | None = None,
) -> ArtifactInventory:
    """Verify every expected report and log file, naming all omissions explicitly."""
    resolved_report = report_dir.resolve()
    resolved_cache = cache_root.resolve()
    resolved_workspace = workspace_dir.resolve() if workspace_dir is not None else None
    resolved_report.mkdir(parents=True, exist_ok=True)

    checks = tuple(
        _check_single_artifact(spec, resolved_report, resolved_workspace)
        for spec in expected_artifacts(phase, resolved_report, resolved_cache)
    )
    present = tuple(
        item.label for item in checks if item.presence is ArtifactPresence.PRESENT
    )
    missing = tuple(
        item.label for item in checks if item.presence is not ArtifactPresence.PRESENT
    )
    summary = _summarize_inventory(phase, checks, present, missing)
    completeness = summary.completeness
    diagnostic = summary.diagnostic

    inventory = ArtifactInventory(
        phase=phase,
        report_dir=resolved_report,
        cache_root=resolved_cache,
        completeness=completeness,
        checks=checks,
        present_labels=present,
        missing_labels=missing,
        diagnostic=diagnostic,
    )
    inventory_path = resolved_report / INVENTORY_REPORT_NAME
    inventory_path.write_text(_inventory_to_json(inventory), encoding="utf-8")

    _write_github_outputs(
        {
            "completeness": wire_value(completeness),
            "present_count": str(len(present)),
            "missing_count": str(len(missing)),
            "missing_files": ", ".join(missing),
            "inventory_path": str(inventory_path),
        }
    )

    if completeness is InventoryCompleteness.COMPLETE:
        print(diagnostic)
    else:
        print(f"::warning::{diagnostic}")
        for item in checks:
            if item.presence is not ArtifactPresence.PRESENT:
                print(f"  - {item.label}: {item.detail}")

    return inventory


def load_session_stats_from_file(path: Path) -> SessionStatsResult:
    """Load and classify `<report-dir>/session-end.json` for summary rendering."""
    if not path.is_file():
        return SessionStatsResult(
            status=SessionStatsStatus.UNAVAILABLE,
            hits=None,
            misses=None,
            hit_rate=None,
            returncode=None,
            stderr_excerpt="<empty>",
            stdout_excerpt="<empty>",
            diagnostic=(
                f"session report missing at {path}; absent telemetry — do not "
                "diagnose a cache regression from missing session stats."
            ),
            raw_json=None,
        )
    try:
        content = path.read_text(encoding="utf-8")
    except OSError as exc:
        return SessionStatsResult(
            status=SessionStatsStatus.UNAVAILABLE,
            hits=None,
            misses=None,
            hit_rate=None,
            returncode=None,
            stderr_excerpt=sanitize_excerpt(str(exc)),
            stdout_excerpt="<empty>",
            diagnostic=(
                f"could not read session report at {path} ({exc}); absent "
                "telemetry — do not diagnose a cache regression."
            ),
            raw_json=None,
        )
    return parse_session_end_result(0, content, "")


def emit_summary(
    phase: BenchPhase,
    fixture: str,
    build_outcome: BuildOutcome,
    elapsed_ms: str,
    cache_hit: str,
    cache_prefix: str,
    report_dir: Path | None,
) -> int:
    """Render cold/warm build summary and artifact inventory to step summary."""
    title = (
        f"### Cold build ({fixture})"
        if phase is BenchPhase.COLD
        else f"### Warm build ({fixture})"
    )
    elapsed_display = elapsed_ms.strip() or "unavailable"
    restore_display = "hit" if _env.flag_value(cache_hit) else "miss"

    lines = [
        title,
        "",
        "| Field | Value |",
        "| --- | --- |",
        f"| build outcome | `{wire_value(build_outcome)}` |",
        f"| elapsed_ms | `{elapsed_display}` |",
        f"| zccache-cache restore | `{restore_display}` |",
        f"| cache key | `{cache_prefix}-...` |",
    ]

    if phase is BenchPhase.WARM:
        stats = (
            load_session_stats_from_file(report_dir.resolve() / SESSION_REPORT_NAME)
            if report_dir is not None
            else SessionStatsResult(
                status=SessionStatsStatus.UNAVAILABLE,
                hits=None,
                misses=None,
                hit_rate=None,
                returncode=None,
                stderr_excerpt="<empty>",
                stdout_excerpt="<empty>",
                diagnostic="report directory unavailable; session telemetry not collected.",
                raw_json=None,
            )
        )
        status_text = wire_value(stats.status)
        hits_display = str(stats.hits) if stats.hits is not None else status_text
        misses_display = str(stats.misses) if stats.misses is not None else status_text
        rate_display = (
            f"{stats.hit_rate * 100.0:.1f}% ({stats.hit_rate:.4f})"
            if stats.hit_rate is not None
            else status_text
        )
        lines.extend(
            (
                f"| session stats status | `{status_text}` |",
                f"| compile hits | `{hits_display}` |",
                f"| compile misses | `{misses_display}` |",
                f"| compile hit_rate | `{rate_display}` |",
                f"| telemetry note | {stats.diagnostic} |",
            )
        )

    if report_dir is not None:
        inventory = parse_inventory_file(report_dir.resolve() / INVENTORY_REPORT_NAME)
        if inventory is not None:
            lines.extend(
                (
                    "",
                    f"#### Artifact inventory (`{wire_value(inventory.completeness)}`)",
                    "",
                    inventory.diagnostic,
                    "",
                    "| Artifact | Status | Details |",
                    "| --- | --- | --- |",
                )
            )
            for item in inventory.checks:
                lines.append(
                    f"| `{item.label}` | `{wire_value(item.presence)}` | {item.detail} |"
                )

    _append_step_summary("\n".join(lines) + "\n")
    return 0


class _PerfCommand(Enum):
    CAPTURE_SESSION = "capture-session"
    FLUSH_SHUTDOWN = "flush-shutdown"
    VERIFY_REPORTS = "verify-reports"
    EMIT_SUMMARY = "emit-summary"


class _CaptureSessionArgs(NamedTuple):
    report_dir: str
    build_outcome: BuildOutcome
    soldr_bin: str


class _FlushShutdownArgs(NamedTuple):
    phase: BenchPhase
    report_dir: str
    build_outcome: BuildOutcome
    shutdown_timeout_seconds: int
    soldr_bin: str


class _VerifyReportsArgs(NamedTuple):
    phase: BenchPhase
    report_dir: str
    cache_root: str
    workspace_dir: str | None


class _EmitSummaryArgs(NamedTuple):
    phase: BenchPhase
    fixture: str
    build_outcome: BuildOutcome
    elapsed_ms: str
    cache_hit: str
    cache_prefix: str
    report_dir: str


def _parse_capture_session_args(raw: argparse.Namespace) -> _CaptureSessionArgs:
    if (
        not isinstance(raw.report_dir, str)
        or not isinstance(raw.build_outcome, str)
        or not isinstance(raw.soldr_bin, str)
    ):
        raise ValueError("Invalid parsed capture-session arguments")
    return _CaptureSessionArgs(
        report_dir=raw.report_dir,
        build_outcome=parse_build_outcome(raw.build_outcome),
        soldr_bin=raw.soldr_bin,
    )


def _parse_flush_shutdown_args(raw: argparse.Namespace) -> _FlushShutdownArgs:
    if (
        not isinstance(raw.phase, str)
        or not isinstance(raw.report_dir, str)
        or not isinstance(raw.build_outcome, str)
        or not isinstance(raw.shutdown_timeout_seconds, int)
        or not isinstance(raw.soldr_bin, str)
    ):
        raise ValueError("Invalid parsed flush-shutdown arguments")
    return _FlushShutdownArgs(
        phase=parse_bench_phase(raw.phase),
        report_dir=raw.report_dir,
        build_outcome=parse_build_outcome(raw.build_outcome),
        shutdown_timeout_seconds=raw.shutdown_timeout_seconds,
        soldr_bin=raw.soldr_bin,
    )


def _parse_verify_reports_args(raw: argparse.Namespace) -> _VerifyReportsArgs:
    if (
        not isinstance(raw.phase, str)
        or not isinstance(raw.report_dir, str)
        or not isinstance(raw.cache_root, str)
        or not isinstance(raw.workspace_dir, str | None)
    ):
        raise ValueError("Invalid parsed verify-reports arguments")
    return _VerifyReportsArgs(
        phase=parse_bench_phase(raw.phase),
        report_dir=raw.report_dir,
        cache_root=raw.cache_root,
        workspace_dir=raw.workspace_dir,
    )


def _parse_emit_summary_args(raw: argparse.Namespace) -> _EmitSummaryArgs:
    if (
        not isinstance(raw.phase, str)
        or not isinstance(raw.fixture, str)
        or not isinstance(raw.build_outcome, str)
        or not isinstance(raw.elapsed_ms, str)
        or not isinstance(raw.cache_hit, str)
        or not isinstance(raw.cache_prefix, str)
        or not isinstance(raw.report_dir, str)
    ):
        raise ValueError("Invalid parsed emit-summary arguments")
    return _EmitSummaryArgs(
        phase=parse_bench_phase(raw.phase),
        fixture=raw.fixture,
        build_outcome=parse_build_outcome(raw.build_outcome),
        elapsed_ms=raw.elapsed_ms,
        cache_hit=raw.cache_hit,
        cache_prefix=raw.cache_prefix,
        report_dir=raw.report_dir,
    )


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _CaptureSessionArgs | _FlushShutdownArgs | _VerifyReportsArgs | _EmitSummaryArgs:
    raw = parser.parse_args(argv)
    match _PerfCommand(raw.subcommand):
        case _PerfCommand.CAPTURE_SESSION:
            return _parse_capture_session_args(raw)
        case _PerfCommand.FLUSH_SHUTDOWN:
            return _parse_flush_shutdown_args(raw)
        case _PerfCommand.VERIFY_REPORTS:
            return _parse_verify_reports_args(raw)
        case _PerfCommand.EMIT_SUMMARY:
            return _parse_emit_summary_args(raw)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").split("\n\n", 1)[0])
    sub = parser.add_subparsers(dest="subcommand", required=True)

    p_session = sub.add_parser("capture-session")
    p_session.add_argument("--report-dir", required=True)
    p_session.add_argument("--build-outcome", default="unknown")
    p_session.add_argument("--soldr-bin", default="soldr")

    p_flush = sub.add_parser("flush-shutdown")
    p_flush.add_argument("--phase", choices=("cold", "warm"), required=True)
    p_flush.add_argument("--report-dir", required=True)
    p_flush.add_argument("--build-outcome", default="unknown")
    p_flush.add_argument("--shutdown-timeout-seconds", type=int, default=60)
    p_flush.add_argument("--soldr-bin", default="soldr")

    p_verify = sub.add_parser("verify-reports")
    p_verify.add_argument("--phase", choices=("cold", "warm"), required=True)
    p_verify.add_argument("--report-dir", required=True)
    p_verify.add_argument("--cache-root", required=True)
    p_verify.add_argument("--workspace-dir", default=None)

    p_summary = sub.add_parser("emit-summary")
    p_summary.add_argument("--phase", choices=("cold", "warm"), required=True)
    p_summary.add_argument("--fixture", required=True)
    p_summary.add_argument("--build-outcome", default="unknown")
    p_summary.add_argument("--elapsed-ms", default="")
    p_summary.add_argument("--cache-hit", default="")
    p_summary.add_argument("--cache-prefix", required=True)
    p_summary.add_argument("--report-dir", default="")

    args = _parse_cli_args(parser, argv)

    if isinstance(args, _CaptureSessionArgs):
        capture_session_stats(Path(args.report_dir), soldr_bin=args.soldr_bin)
        return 0

    if isinstance(args, _FlushShutdownArgs):
        return run_flush_and_shutdown(
            args.phase,
            Path(args.report_dir),
            args.build_outcome,
            shutdown_timeout_seconds=args.shutdown_timeout_seconds,
            soldr_bin=args.soldr_bin,
        )

    if isinstance(args, _VerifyReportsArgs):
        workspace = Path(args.workspace_dir) if args.workspace_dir else None
        verify_reports(
            args.phase,
            Path(args.report_dir),
            Path(args.cache_root),
            workspace_dir=workspace,
        )
        return 0

    report_dir = Path(args.report_dir) if args.report_dir.strip() else None
    return emit_summary(
        args.phase,
        args.fixture,
        args.build_outcome,
        args.elapsed_ms,
        args.cache_hit,
        args.cache_prefix,
        report_dir,
    )


if __name__ == "__main__":
    sys.exit(main())
