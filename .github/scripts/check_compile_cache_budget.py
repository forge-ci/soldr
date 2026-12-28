#!/usr/bin/env python3
"""Typed warm compile-budget and third-party zccache hit-rate CI guard (soldr#5476).

Sub-issue 5 of forge-ci/soldr#5471: prevents silent cache-bust regressions such
as job 160834942598 (10.1% zccache hit rate, 515s compile wall time, 17,195
`context_not_found` misses, and bootstrap vs source Forge codegen plugin sha256
drift) from landing without a loud diagnostic or hard gate.

Architecture:
1. Eagerly parse CLI flags, `compile-journal-analysis.json`, and build/ci-test
   logs at the edge into a frozen `CompileCacheSnapshot` record.
2. Evaluate `evaluate_compile_cache_budget(snapshot, policy)` as a pure decision
   function returning a typed `CompileBudgetVerdict` with exhaustive `Enum`
   reasons (`LOW_HIT_RATE`, `COMPILE_WALL_EXCEEDED`, `PLUGIN_SHA_DRIFT`,
   `CONTEXT_NOT_FOUND_SPIKE`, `OK`).
3. Render console diagnostics, optional JSON report, and `$GITHUB_STEP_SUMMARY`
   Markdown table (defaulting to `report-only` until #5472-#5475 land, with
   `--enforce` ready for strict gating).
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import json
import re
import sys
from collections.abc import Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "src"))
import soldr._cli_schemas as _cli_schemas  # noqa: E402  # pylint: disable=wrong-import-position
import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

DEFAULT_MIN_THIRD_PARTY_HIT_RATE_PCT: float = 95.0
DEFAULT_MAX_COMPILE_WALL_SECONDS: float = 60.0
DEFAULT_MAX_CONTEXT_NOT_FOUND: int = 50
DEFAULT_MIN_THIRD_PARTY_SAMPLES: int = 10

_ANSI_RE = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")
_LOG_PREFIX = r"(?:[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9:.]+Z\s+|\s*\d+\.\d{2}\s+)?"
_PLUGIN_SHA_RE = re.compile(
    r"codegen backend=forge\s*\([^)]*plugin sha256=([0-9a-fA-F]{64})\)"
)
_NEXTEST_COMPILE_MS_RE = re.compile(
    rf"^{_LOG_PREFIX}soldr ci-test: stage `nextest-compile` completed in (\d+) ms\s*$",
    re.MULTILINE,
)
_DRIVER_WALL_SECS_RE = re.compile(r"driver_build_wall_seconds=([0-9]+(?:\.[0-9]+)?)")
_CARGO_FINISHED_RE = re.compile(
    r"Finished\s+`[^`]+`[^\n]*?\bin\s+(?:(?P<mins>\d+)m\s+)?(?P<secs>[0-9]+(?:\.[0-9]+)?)s"
)
_DUPLICATE_IDENTITY_RE = re.compile(
    r"warning:\s+soldr ci-test:\s+duplicate compiler identity\b"
)


class BudgetMode(Enum):
    """Whether budget breaches emit a warning or fail the CI step."""

    REPORT_ONLY = "report-only"
    ENFORCE = "enforce"


class BudgetReason(Enum):
    """Typed verdict reason codes for compile cache budget evaluation."""

    OK = "ok"
    LOW_HIT_RATE = "low_hit_rate"
    COMPILE_WALL_EXCEEDED = "compile_wall_exceeded"
    PLUGIN_SHA_DRIFT = "plugin_sha_drift"
    CONTEXT_NOT_FOUND_SPIKE = "context_not_found_spike"


class BudgetStatus(Enum):
    """Overall evaluation outcome."""

    PASS = "pass"
    WARN = "warn"
    FAIL = "fail"


class AlignmentBackend(Enum):
    """Codegen backend recorded in `codegen-plugin-alignment.json`."""

    FORGE = "forge"
    LLVM = "llvm"


@dataclass(frozen=True)
class CompileCacheSnapshot:
    """Eagerly parsed compile-budget & zccache metrics for one CI job."""

    build_soldr_wall_seconds: float | None
    nextest_compile_wall_seconds: float | None
    third_party_hits: int
    third_party_misses: int
    context_not_found_count: int
    bootstrap_plugin_sha256: str | None
    source_plugin_sha256: str | None
    duplicate_identities_count: int = 0
    mode: BudgetMode = BudgetMode.REPORT_ONLY

    @property
    def total_compile_wall_seconds(self) -> float | None:
        """Combined Build soldr + nextest-compile wall time when measured."""
        if (
            self.build_soldr_wall_seconds is None
            and self.nextest_compile_wall_seconds is None
        ):
            return None
        return (self.build_soldr_wall_seconds or 0.0) + (
            self.nextest_compile_wall_seconds or 0.0
        )

    @property
    def third_party_total(self) -> int:
        """Total third-party compile records evaluated (hits + misses)."""
        return self.third_party_hits + self.third_party_misses

    @property
    def third_party_hit_rate_pct(self) -> float | None:
        """Third-party zccache hit rate in percent, or None when unmeasured."""
        total = self.third_party_total
        if total <= 0:
            return None
        return (100.0 * self.third_party_hits) / total


@dataclass(frozen=True)
class CompileBudgetPolicy:
    """Thresholds governing warm Linux x64 compile wall time and cache hit rate."""

    min_third_party_hit_rate_pct: float = DEFAULT_MIN_THIRD_PARTY_HIT_RATE_PCT
    max_compile_wall_seconds: float = DEFAULT_MAX_COMPILE_WALL_SECONDS
    max_context_not_found: int = DEFAULT_MAX_CONTEXT_NOT_FOUND
    min_third_party_samples: int = DEFAULT_MIN_THIRD_PARTY_SAMPLES


@dataclass(frozen=True)
class BudgetFinding:
    """One concrete threshold violation with actionable diagnosis."""

    reason: BudgetReason
    summary: str
    remediation: str


@dataclass(frozen=True)
class CompileBudgetVerdict:
    """Pure decision result from `evaluate_compile_cache_budget`."""

    status: BudgetStatus
    reasons: tuple[BudgetReason, ...]
    findings: tuple[BudgetFinding, ...]
    snapshot: CompileCacheSnapshot
    policy: CompileBudgetPolicy
    exit_code: int


@dataclass(frozen=True)
class JournalMetrics:
    """Typed subset of `analyze_compile_journal.py` JSON output."""

    third_party_hits: int
    third_party_misses: int
    context_not_found_count: int


@dataclass(frozen=True)
class JournalParseResult:
    """Outcome of parsing `compile-journal-analysis.json`."""

    metrics: JournalMetrics | None
    error: str | None


@dataclass(frozen=True)
class CiStageReportParseResult:
    """Outcome of parsing a typed `CiStageReport` JSON receipt."""

    report: _cli_schemas.CiStageReport | None
    error: str | None


@dataclass(frozen=True)
class SnapshotParseResult:
    """Outcome of eagerly parsing CLI, JSON, and log inputs."""

    snapshot: CompileCacheSnapshot
    notes: tuple[str, ...]


class JsonObject(dict[str, object]):
    """Typed JSON object mapping adapter (PY-002)."""


@dataclass(frozen=True)
class ParsedLogSignals:
    """Typed signals extracted from driver build and ci-test logs."""

    build_soldr_wall_seconds: float | None
    nextest_compile_wall_seconds: float | None
    bootstrap_plugin_sha256: str | None
    source_plugin_sha256: str | None
    duplicate_identities_count: int


@dataclass(frozen=True)
class BudgetCliArgs:
    """Parsed CLI options for `check_compile_cache_budget.py`."""

    summary_json: Path | None
    build_log: Path | None
    ci_test_log: Path | None
    ci_stage_report: Path | None = None
    alignment_json: Path | None = None
    build_wall_seconds: float | None = None
    nextest_compile_wall_seconds: float | None = None
    bootstrap_plugin_sha256: str | None = None
    source_plugin_sha256: str | None = None
    mode: BudgetMode = BudgetMode.REPORT_ONLY
    policy: CompileBudgetPolicy = CompileBudgetPolicy()
    json_out: Path | None = None
    summary_md_out: Path | None = None


# stringly: edge
def _mode_wire(mode: BudgetMode) -> str:
    return mode.value


# stringly: edge
def _reason_wire(reason: BudgetReason) -> str:
    return reason.value


# stringly: edge
def _status_wire(status: BudgetStatus) -> str:
    return status.value


# stringly: edge
def _alignment_backend_wire(backend: AlignmentBackend) -> str:
    return backend.value


def _parse_alignment_backend(raw: object) -> AlignmentBackend | None:
    if not isinstance(raw, str):
        return None
    normalized = raw.strip().lower()
    for candidate in AlignmentBackend:
        if _alignment_backend_wire(candidate) == normalized:
            return candidate
    return None


def parse_budget_mode(raw: str) -> BudgetMode:
    """Parse CLI budget mode string into a `BudgetMode` enum."""
    normalized = raw.strip().lower()
    for candidate in BudgetMode:
        if _mode_wire(candidate) == normalized:
            return candidate
    valid = ", ".join(_mode_wire(candidate) for candidate in BudgetMode)
    raise ValueError(f"unknown budget mode {raw!r}; expected one of: {valid}")


def _normalize_sha256(raw: str | None) -> str | None:
    if raw is None:
        return None
    cleaned = raw.strip().lower()
    return cleaned if cleaned else None


def evaluate_compile_cache_budget(
    snapshot: CompileCacheSnapshot,
    policy: CompileBudgetPolicy,
) -> CompileBudgetVerdict:
    """Evaluate a parsed compile-cache snapshot against budget thresholds.

    Pure decision function: performs no filesystem or environment reads.
    """
    findings: list[BudgetFinding] = []

    hit_rate = snapshot.third_party_hit_rate_pct
    if (
        hit_rate is not None
        and snapshot.third_party_total >= policy.min_third_party_samples
        and hit_rate < policy.min_third_party_hit_rate_pct
    ):
        extra_cause = (
            f" ({snapshot.duplicate_identities_count} duplicate compiler identities "
            "detected — check [dev-dependencies] feature splits, #5472)"
            if snapshot.duplicate_identities_count > 0
            else ""
        )
        findings.append(
            BudgetFinding(
                reason=BudgetReason.LOW_HIT_RATE,
                summary=(
                    f"third-party zccache hit rate {hit_rate:.1f}% "
                    f"({snapshot.third_party_hits} hits / "
                    f"{snapshot.third_party_misses} misses) is below "
                    f"the >= {policy.min_third_party_hit_rate_pct:.1f}% budget"
                    f"{extra_cause}"
                ),
                remediation=(
                    "Inspect plugin sha256 alignment (#5474), schema-keyed "
                    "zccache daemon-state (#5474), and unified [dev-dependencies] "
                    "features (#5472)."
                ),
            )
        )

    total_wall = snapshot.total_compile_wall_seconds
    if total_wall is not None and total_wall > policy.max_compile_wall_seconds:
        build_part = (
            f"{snapshot.build_soldr_wall_seconds:.1f}s"
            if snapshot.build_soldr_wall_seconds is not None
            else "n/a"
        )
        nextest_part = (
            f"{snapshot.nextest_compile_wall_seconds:.1f}s"
            if snapshot.nextest_compile_wall_seconds is not None
            else "n/a"
        )
        findings.append(
            BudgetFinding(
                reason=BudgetReason.COMPILE_WALL_EXCEEDED,
                summary=(
                    f"warm compile wall time {total_wall:.1f}s "
                    f"(Build soldr={build_part}, nextest-compile={nextest_part}) "
                    f"exceeds the <= {policy.max_compile_wall_seconds:.1f}s budget"
                ),
                remediation=(
                    "Check headless UI decoupling (#5475), shared soldr_cli lib "
                    "reuse (#5473), and zccache hit rate (#5471)."
                ),
            )
        )

    bootstrap_sha = _normalize_sha256(snapshot.bootstrap_plugin_sha256)
    source_sha = _normalize_sha256(snapshot.source_plugin_sha256)
    if (
        bootstrap_sha is not None
        and source_sha is not None
        and bootstrap_sha != source_sha
    ):
        findings.append(
            BudgetFinding(
                reason=BudgetReason.PLUGIN_SHA_DRIFT,
                summary=(
                    "Forge codegen plugin sha256 drift between bootstrap soldr "
                    f"({bootstrap_sha[:12]}...) and source soldr "
                    f"({source_sha[:12]}...)"
                ),
                remediation=(
                    "Align bootstrap soldr and crates/soldr-fetch/src/fetch/"
                    "forge-pins.json so -Zcodegen-backend hashes match across "
                    "Build soldr and ci-test (#5474)."
                ),
            )
        )

    if snapshot.context_not_found_count > policy.max_context_not_found:
        findings.append(
            BudgetFinding(
                reason=BudgetReason.CONTEXT_NOT_FOUND_SPIKE,
                summary=(
                    f"zccache context_not_found spike: "
                    f"{snapshot.context_not_found_count:,} misses "
                    f"(budget <= {policy.max_context_not_found:,})"
                ),
                remediation=(
                    "Key zccache daemon-state by cache schema instead of "
                    "per-binary hash so PR builds reuse warm contexts (#5474)."
                ),
            )
        )

    if not findings:
        return CompileBudgetVerdict(
            status=BudgetStatus.PASS,
            reasons=(BudgetReason.OK,),
            findings=(),
            snapshot=snapshot,
            policy=policy,
            exit_code=0,
        )

    reasons = tuple(finding.reason for finding in findings)
    match snapshot.mode:
        case BudgetMode.REPORT_ONLY:
            return CompileBudgetVerdict(
                status=BudgetStatus.WARN,
                reasons=reasons,
                findings=tuple(findings),
                snapshot=snapshot,
                policy=policy,
                exit_code=0,
            )
        case BudgetMode.ENFORCE:
            return CompileBudgetVerdict(
                status=BudgetStatus.FAIL,
                reasons=reasons,
                findings=tuple(findings),
                snapshot=snapshot,
                policy=policy,
                exit_code=1,
            )


def _as_non_neg_int(value: object, default: int = 0) -> int:
    if isinstance(value, int) and not isinstance(value, bool) and value >= 0:
        return value
    return default


def _as_json_object(value: object) -> JsonObject:
    out = JsonObject()
    if isinstance(value, dict):
        for k, v in value.items():  # pyright: ignore[reportUnknownVariableType]
            if isinstance(k, str):
                out[k] = v  # pyright: ignore[reportUnknownVariableType]
    return out


def parse_journal_metrics(summary_path: Path) -> JournalParseResult:
    """Read `analyze_compile_journal.py` JSON into a `JournalParseResult`."""
    try:
        raw_text = summary_path.read_text(encoding="utf-8")
        loaded: object = json.loads(raw_text)
    except (OSError, ValueError) as exc:
        return JournalParseResult(
            metrics=None,
            error=(
                f"check_compile_cache_budget: could not read --summary-json "
                f"{summary_path}: {exc}"
            ),
        )
    data = _as_json_object(loaded)
    if not isinstance(loaded, dict):
        return JournalParseResult(
            metrics=None,
            error=(
                f"check_compile_cache_budget: --summary-json {summary_path} "
                "is not a JSON object"
            ),
        )
    third_party = _as_json_object(data.get("third_party"))
    cost = _as_json_object(data.get("cost"))
    miss_reasons = _as_json_object(data.get("miss_reasons"))

    hits = _as_non_neg_int(third_party.get("hits"), 0)
    raw_strict_misses = cost.get("third_party_miss_records")
    if (
        isinstance(raw_strict_misses, int)
        and not isinstance(raw_strict_misses, bool)
        and raw_strict_misses >= 0
    ):
        misses = raw_strict_misses
    else:
        misses = _as_non_neg_int(third_party.get("misses"), 0)
    context_not_found = _as_non_neg_int(miss_reasons.get("context_not_found"), 0)
    return JournalParseResult(
        metrics=JournalMetrics(
            third_party_hits=hits,
            third_party_misses=misses,
            context_not_found_count=context_not_found,
        ),
        error=None,
    )


def _strip_ansi(text: str) -> str:
    return _ANSI_RE.sub("", text)


def _extract_plugin_shas(clean_text: str) -> list[str]:
    return [match.group(1).lower() for match in _PLUGIN_SHA_RE.finditer(clean_text)]


def _extract_build_wall_seconds(clean_text: str) -> float | None:
    explicit = _DRIVER_WALL_SECS_RE.search(clean_text)
    if explicit is not None:
        return float(explicit.group(1))
    finished = _CARGO_FINISHED_RE.search(clean_text)
    if finished is not None:
        mins = int(finished.group("mins")) if finished.group("mins") else 0
        secs = float(finished.group("secs"))
        return mins * 60.0 + secs
    return None


def _extract_nextest_compile_wall_seconds(clean_text: str) -> float | None:
    """Extract Stage 2's `nextest-compile` duration from ci-test logs.

    Takes the first top-level completion line so mock Stage 3 unit-test output
    emitting a synthetic `nextest-compile` line later in the log can never
    overwrite Stage 2's real duration (#5748).
    """
    match = _NEXTEST_COMPILE_MS_RE.search(clean_text)
    if match is None:
        return None
    return int(match.group(1)) / 1000.0


def parse_log_signals(
    build_log_path: Path | None,
    ci_test_log_path: Path | None,
) -> ParsedLogSignals:
    """Extract timing, plugin sha256, and duplicate-identity signals from logs."""
    build_wall: float | None = None
    nextest_wall: float | None = None
    bootstrap_sha: str | None = None
    source_sha: str | None = None
    duplicate_identities = 0

    if build_log_path is not None and build_log_path.is_file():
        try:
            clean_build = _strip_ansi(
                build_log_path.read_text(encoding="utf-8", errors="replace")
            )
        except OSError:
            clean_build = ""
        if clean_build:
            build_wall = _extract_build_wall_seconds(clean_build)
            shas = _extract_plugin_shas(clean_build)
            if shas:
                bootstrap_sha = shas[0]

    if ci_test_log_path is not None and ci_test_log_path.is_file():
        try:
            clean_ci = _strip_ansi(
                ci_test_log_path.read_text(encoding="utf-8", errors="replace")
            )
        except OSError:
            clean_ci = ""
        if clean_ci:
            nextest_wall = _extract_nextest_compile_wall_seconds(clean_ci)
            duplicate_identities = len(_DUPLICATE_IDENTITY_RE.findall(clean_ci))
            shas = _extract_plugin_shas(clean_ci)
            if shas:
                # ci-test.log is produced strictly by `$source_soldr`; never copy
                # one of its SHA lines into `bootstrap_sha` when `driver-build.log`
                # lacked a Forge line, or LLVM-vs-Forge / missing-bootstrap drift
                # is silently masked as aligned (soldr#5671).
                source_sha = shas[-1]

    return ParsedLogSignals(
        build_soldr_wall_seconds=build_wall,
        nextest_compile_wall_seconds=nextest_wall,
        bootstrap_plugin_sha256=bootstrap_sha,
        source_plugin_sha256=source_sha,
        duplicate_identities_count=duplicate_identities,
    )


def _parse_alignment_json_bootstrap_sha(alignment_path: Path) -> str | None:
    """Read bootstrap Forge plugin sha256 from `codegen-plugin-alignment.json`."""
    try:
        loaded: object = json.loads(alignment_path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    data = _as_json_object(loaded)
    if not isinstance(loaded, dict):
        return None
    bootstrap = _as_json_object(data.get("bootstrap"))
    if _parse_alignment_backend(bootstrap.get("backend")) is AlignmentBackend.FORGE:
        raw_sha = bootstrap.get("plugin_sha256")
        if isinstance(raw_sha, str):
            return _normalize_sha256(raw_sha)
    return None


def _parse_ci_stage_report(receipt_path: Path) -> CiStageReportParseResult:
    """Read and strictly decode a typed `CiStageReport` JSON receipt (#5753, #5748)."""
    try:
        raw_text = receipt_path.read_text(encoding="utf-8")
        report = _cli_schemas.decode_ci_stage_report_json(raw_text)
    except (OSError, _cli_schemas.CliSchemaError) as exc:
        return CiStageReportParseResult(
            report=None,
            error=(
                f"check_compile_cache_budget: could not read --ci-stage-report "
                f"{receipt_path}: {exc}"
            ),
        )
    return CiStageReportParseResult(report=report, error=None)


def parse_compile_cache_snapshot(cli: BudgetCliArgs) -> SnapshotParseResult:
    """Eagerly assemble a `CompileCacheSnapshot` from CLI args, JSON, receipts, and logs."""
    notes: list[str] = []
    journal: JournalMetrics | None = None
    if cli.summary_json is not None:
        parsed_journal = parse_journal_metrics(cli.summary_json)
        journal = parsed_journal.metrics
        if parsed_journal.error is not None:
            notes.append(parsed_journal.error)

    receipt: _cli_schemas.CiStageReport | None = None
    if cli.ci_stage_report is not None:
        parsed_receipt = _parse_ci_stage_report(cli.ci_stage_report)
        receipt = parsed_receipt.report
        if parsed_receipt.error is not None:
            notes.append(parsed_receipt.error)

    signals = parse_log_signals(cli.build_log, cli.ci_test_log)
    alignment_bootstrap_sha = (
        _parse_alignment_json_bootstrap_sha(cli.alignment_json)
        if cli.alignment_json is not None and cli.alignment_json.is_file()
        else None
    )
    receipt_nextest_wall = (
        receipt.stage_duration_seconds(_cli_schemas.CiStageId.NEXTEST_COMPILE)
        if receipt is not None
        else None
    )
    receipt_source_sha = (
        receipt.codegen.plugin_sha256
        if receipt is not None
        and receipt.codegen is not None
        and receipt.codegen.backend is _cli_schemas.ResolvedCodegenBackend.FORGE
        else None
    )
    build_wall = (
        cli.build_wall_seconds
        if cli.build_wall_seconds is not None
        else signals.build_soldr_wall_seconds
    )
    nextest_wall = (
        cli.nextest_compile_wall_seconds
        if cli.nextest_compile_wall_seconds is not None
        else (
            receipt_nextest_wall
            if receipt_nextest_wall is not None
            else signals.nextest_compile_wall_seconds
        )
    )
    bootstrap_sha = _normalize_sha256(
        cli.bootstrap_plugin_sha256
        if cli.bootstrap_plugin_sha256 is not None
        else (
            signals.bootstrap_plugin_sha256
            if signals.bootstrap_plugin_sha256 is not None
            else alignment_bootstrap_sha
        )
    )
    source_sha = _normalize_sha256(
        cli.source_plugin_sha256
        if cli.source_plugin_sha256 is not None
        else (
            receipt_source_sha
            if receipt_source_sha is not None
            else signals.source_plugin_sha256
        )
    )
    hits = (
        journal.third_party_hits
        if journal is not None
        else (receipt.zccache.hits if receipt is not None else 0)
    )
    misses = (
        journal.third_party_misses
        if journal is not None
        else (receipt.zccache.misses if receipt is not None else 0)
    )
    context_not_found = (
        journal.context_not_found_count
        if journal is not None
        else (receipt.zccache.context_not_found if receipt is not None else 0)
    )
    duplicate_identities = (
        receipt.duplicate_identities_count
        if receipt is not None
        else signals.duplicate_identities_count
    )

    snapshot = CompileCacheSnapshot(
        build_soldr_wall_seconds=build_wall,
        nextest_compile_wall_seconds=nextest_wall,
        third_party_hits=hits,
        third_party_misses=misses,
        context_not_found_count=context_not_found,
        bootstrap_plugin_sha256=bootstrap_sha,
        source_plugin_sha256=source_sha,
        duplicate_identities_count=duplicate_identities,
        mode=cli.mode,
    )
    return SnapshotParseResult(snapshot=snapshot, notes=tuple(notes))


def format_verdict_console(verdict: CompileBudgetVerdict) -> tuple[str, ...]:
    """Render concise console lines (including GitHub Actions annotations)."""
    snap = verdict.snapshot
    pol = verdict.policy
    hit_str = (
        f"{snap.third_party_hit_rate_pct:.1f}% "
        f"({snap.third_party_hits} hits / {snap.third_party_misses} misses)"
        if snap.third_party_hit_rate_pct is not None
        else "n/a (0 third-party records)"
    )
    wall_str = (
        f"{snap.total_compile_wall_seconds:.1f}s"
        if snap.total_compile_wall_seconds is not None
        else "n/a"
    )
    plugin_str = _plugin_status_label(
        snap.bootstrap_plugin_sha256, snap.source_plugin_sha256
    )
    status_label = _status_wire(verdict.status).upper()
    mode_label = _mode_wire(snap.mode)
    reason_csv = ",".join(_reason_wire(reason) for reason in verdict.reasons)

    lines: list[str] = [
        f"check_compile_cache_budget: {status_label} (mode={mode_label}, reasons={reason_csv})",
        (
            f"  third-party zccache hit rate: {hit_str} "
            f"(budget >= {pol.min_third_party_hit_rate_pct:.1f}%)"
        ),
        (
            f"  warm compile wall time:       {wall_str} "
            f"(budget <= {pol.max_compile_wall_seconds:.1f}s)"
        ),
        (
            f"  zccache context_not_found:    {snap.context_not_found_count:,} "
            f"(budget <= {pol.max_context_not_found:,})"
        ),
        f"  forge codegen plugin sha256:  {plugin_str}",
    ]
    if snap.duplicate_identities_count > 0:
        lines.append(
            f"  duplicate compiler identities: {snap.duplicate_identities_count}"
        )

    for finding in verdict.findings:
        prefix = (
            "::error title=Compile Cache Budget::"
            if verdict.status is BudgetStatus.FAIL
            else "::warning title=Compile Cache Budget::"
        )
        lines.append(
            f"{prefix}[{_reason_wire(finding.reason)}] {finding.summary}. "
            f"{finding.remediation}"
        )
    return tuple(lines)


def _plugin_status_label(
    bootstrap_sha: str | None,
    source_sha: str | None,
) -> str:
    b = _normalize_sha256(bootstrap_sha)
    s = _normalize_sha256(source_sha)
    if b is None and s is None:
        return "n/a"
    if b is not None and s is not None:
        if b == s:
            return f"aligned ({b[:12]}...)"
        return f"DRIFT bootstrap={b[:12]}... vs source={s[:12]}..."
    present = b if b is not None else s
    assert present is not None
    return f"single-stage ({present[:12]}...)"


def format_verdict_markdown(verdict: CompileBudgetVerdict) -> str:
    """Render a job-summary Markdown section for `$GITHUB_STEP_SUMMARY`."""
    snap = verdict.snapshot
    pol = verdict.policy
    status_label = _status_wire(verdict.status).upper()
    mode_label = _mode_wire(snap.mode)
    hit_str = (
        f"{snap.third_party_hit_rate_pct:.1f}% "
        f"({snap.third_party_hits:,} hits / {snap.third_party_misses:,} misses)"
        if snap.third_party_hit_rate_pct is not None
        else "n/a"
    )
    wall_str = (
        f"{snap.total_compile_wall_seconds:.1f}s"
        if snap.total_compile_wall_seconds is not None
        else "n/a"
    )
    plugin_str = _plugin_status_label(
        snap.bootstrap_plugin_sha256, snap.source_plugin_sha256
    )

    lines: list[str] = [
        f"### Compile Cache Budget ({status_label} — `{mode_label}`)",
        "",
        "| Metric | Measured | Budget |",
        "| --- | --- | --- |",
        (
            f"| Third-party `zccache` hit rate | {hit_str} | "
            f"`>= {pol.min_third_party_hit_rate_pct:.1f}%` |"
        ),
        (
            f"| Warm compile wall time (`Build soldr` + `nextest-compile`) | "
            f"{wall_str} | `<= {pol.max_compile_wall_seconds:.1f}s` |"
        ),
        (
            f"| `zccache` `context_not_found` | "
            f"{snap.context_not_found_count:,} | "
            f"`<= {pol.max_context_not_found:,}` |"
        ),
        f"| Forge codegen `plugin sha256` | {plugin_str} | aligned |",
    ]
    if snap.duplicate_identities_count > 0:
        lines.append(
            f"| Duplicate compiler identities | {snap.duplicate_identities_count:,} | `0` |"
        )
    if verdict.findings:
        lines.append("")
        lines.append("**Findings & Root Cause:**")
        for finding in verdict.findings:
            lines.append(
                f"- **`{_reason_wire(finding.reason)}`**: {finding.summary} — "
                f"{finding.remediation}"
            )
    lines.append("")
    return "\n".join(lines)


# stringly: edge
def format_verdict_json(verdict: CompileBudgetVerdict) -> str:
    """Serialize a `CompileBudgetVerdict` into a formatted JSON string."""
    snap = verdict.snapshot
    pol = verdict.policy
    payload = JsonObject(
        status=_status_wire(verdict.status),
        mode=_mode_wire(snap.mode),
        exit_code=verdict.exit_code,
        reasons=[_reason_wire(reason) for reason in verdict.reasons],
        findings=[
            JsonObject(
                reason=_reason_wire(finding.reason),
                summary=finding.summary,
                remediation=finding.remediation,
            )
            for finding in verdict.findings
        ],
        snapshot=JsonObject(
            build_soldr_wall_seconds=snap.build_soldr_wall_seconds,
            nextest_compile_wall_seconds=snap.nextest_compile_wall_seconds,
            total_compile_wall_seconds=snap.total_compile_wall_seconds,
            third_party_hits=snap.third_party_hits,
            third_party_misses=snap.third_party_misses,
            third_party_hit_rate_pct=snap.third_party_hit_rate_pct,
            context_not_found_count=snap.context_not_found_count,
            bootstrap_plugin_sha256=snap.bootstrap_plugin_sha256,
            source_plugin_sha256=snap.source_plugin_sha256,
            duplicate_identities_count=snap.duplicate_identities_count,
        ),
        policy=JsonObject(
            min_third_party_hit_rate_pct=pol.min_third_party_hit_rate_pct,
            max_compile_wall_seconds=pol.max_compile_wall_seconds,
            max_context_not_found=pol.max_context_not_found,
            min_third_party_samples=pol.min_third_party_samples,
        ),
    )
    return json.dumps(payload, indent=2) + "\n"


def parse_cli_args(argv: Sequence[str] | None = None) -> BudgetCliArgs:
    """Parse CLI arguments into a frozen `BudgetCliArgs` record."""
    parser = argparse.ArgumentParser(
        description="Typed warm compile-budget and third-party zccache hit-rate CI guard."
    )
    parser.add_argument(
        "--summary-json",
        type=Path,
        default=None,
        help="Path to analyze_compile_journal.py --json-out summary.",
    )
    parser.add_argument(
        "--build-log",
        type=Path,
        default=None,
        help="Path to Build ci-test driver log (for build wall time + bootstrap plugin sha256).",
    )
    parser.add_argument(
        "--ci-test-log",
        type=Path,
        default=None,
        help="Path to ci-test.log (for nextest-compile wall time + source plugin sha256 fallback).",
    )
    parser.add_argument(
        "--ci-stage-report",
        type=Path,
        default=None,
        help="Path to typed `soldr ci-test --receipt-path` JSON receipt (preferred over stdout scraping).",
    )
    parser.add_argument(
        "--alignment-json",
        type=Path,
        default=None,
        help="Optional path to codegen-plugin-alignment.json (bootstrap plugin sha256 fallback).",
    )
    parser.add_argument(
        "--build-wall-seconds",
        type=float,
        default=None,
        help="Override Build soldr wall-clock seconds.",
    )
    parser.add_argument(
        "--nextest-compile-wall-seconds",
        type=float,
        default=None,
        help="Override nextest-compile wall-clock seconds.",
    )
    parser.add_argument(
        "--bootstrap-plugin-sha256",
        type=str,
        default=None,
        help="Override bootstrap soldr Forge codegen plugin sha256.",
    )
    parser.add_argument(
        "--source-plugin-sha256",
        type=str,
        default=None,
        help="Override source soldr Forge codegen plugin sha256.",
    )
    parser.add_argument(
        "--mode",
        type=str,
        default=_mode_wire(BudgetMode.REPORT_ONLY),
        choices=[_mode_wire(mode) for mode in BudgetMode],
        help="Evaluation mode: report-only (default) or enforce.",
    )
    parser.add_argument(
        "--enforce",
        action="store_true",
        help="Shorthand for --mode enforce (exit non-zero on budget breach).",
    )
    parser.add_argument(
        "--min-hit-rate",
        type=float,
        default=DEFAULT_MIN_THIRD_PARTY_HIT_RATE_PCT,
        help=f"Minimum third-party zccache hit rate percent (default: {DEFAULT_MIN_THIRD_PARTY_HIT_RATE_PCT}).",
    )
    parser.add_argument(
        "--max-wall-seconds",
        type=float,
        default=DEFAULT_MAX_COMPILE_WALL_SECONDS,
        help=f"Maximum warm compile wall seconds (default: {DEFAULT_MAX_COMPILE_WALL_SECONDS}).",
    )
    parser.add_argument(
        "--max-context-not-found",
        type=int,
        default=DEFAULT_MAX_CONTEXT_NOT_FOUND,
        help=f"Maximum zccache context_not_found count (default: {DEFAULT_MAX_CONTEXT_NOT_FOUND}).",
    )
    parser.add_argument(
        "--min-samples",
        type=int,
        default=DEFAULT_MIN_THIRD_PARTY_SAMPLES,
        help=f"Minimum third-party records before gating hit rate (default: {DEFAULT_MIN_THIRD_PARTY_SAMPLES}).",
    )
    parser.add_argument(
        "--json-out",
        type=Path,
        default=None,
        help="Optional path to write the structured JSON verdict.",
    )
    parser.add_argument(
        "--summary-md-out",
        type=Path,
        default=None,
        help="Optional path to append Markdown summary (defaults to $GITHUB_STEP_SUMMARY when set).",
    )
    ns = parser.parse_args(list(argv) if argv is not None else None)
    mode = BudgetMode.ENFORCE if ns.enforce else parse_budget_mode(ns.mode)
    return BudgetCliArgs(
        summary_json=ns.summary_json,
        build_log=ns.build_log,
        ci_test_log=ns.ci_test_log,
        ci_stage_report=ns.ci_stage_report,
        alignment_json=ns.alignment_json,
        build_wall_seconds=ns.build_wall_seconds,
        nextest_compile_wall_seconds=ns.nextest_compile_wall_seconds,
        bootstrap_plugin_sha256=ns.bootstrap_plugin_sha256,
        source_plugin_sha256=ns.source_plugin_sha256,
        mode=mode,
        policy=CompileBudgetPolicy(
            min_third_party_hit_rate_pct=ns.min_hit_rate,
            max_compile_wall_seconds=ns.max_wall_seconds,
            max_context_not_found=ns.max_context_not_found,
            min_third_party_samples=ns.min_samples,
        ),
        json_out=ns.json_out,
        summary_md_out=ns.summary_md_out,
    )


def _append_markdown_summary(target: Path, markdown: str) -> None:
    try:
        target.parent.mkdir(parents=True, exist_ok=True)
        with target.open("a", encoding="utf-8") as handle:
            handle.write("\n" + markdown)
    except OSError as exc:
        print(
            f"check_compile_cache_budget: could not write summary markdown "
            f"{target}: {exc}"
        )


def main(argv: Sequence[str] | None = None) -> int:
    """CLI entrypoint: parse inputs, evaluate budget, publish diagnostics."""
    cli = parse_cli_args(argv)
    parsed = parse_compile_cache_snapshot(cli)
    for note in parsed.notes:
        print(note)

    verdict = evaluate_compile_cache_budget(parsed.snapshot, cli.policy)
    for line in format_verdict_console(verdict):
        print(line)

    if cli.json_out is not None:
        try:
            cli.json_out.parent.mkdir(parents=True, exist_ok=True)
            cli.json_out.write_text(
                format_verdict_json(verdict),
                encoding="utf-8",
            )
        except OSError as exc:
            print(
                f"check_compile_cache_budget: could not write --json-out "
                f"{cli.json_out}: {exc}"
            )

    summary_target = cli.summary_md_out
    if summary_target is None:
        step_summary = _env.get(EnvKey.GITHUB_STEP_SUMMARY)
        if step_summary:
            summary_target = Path(step_summary)
    if summary_target is not None:
        _append_markdown_summary(summary_target, format_verdict_markdown(verdict))

    return verdict.exit_code


if __name__ == "__main__":
    raise SystemExit(main())
