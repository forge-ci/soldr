"""Typed wall-clock SLA monitor and diagnostic for remote attestation (soldr#5479).

Tracks per-stage attestation wall-clock timings and emits a loud warning whenever
remote attestation exceeds the 120-second SLA budget so regressions are caught
and filed immediately.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import sys
from dataclasses import dataclass
from enum import Enum
from typing import TextIO, assert_never

DEFAULT_REMOTE_ATTEST_SLA_SECS: float = 120.0


class AttestExecutionMode(Enum):
    """Where attestation executed."""

    REMOTE_DELL = "remote-dell"
    LOCAL_PROOFT = "local-prooft"


class SlaVerdict(Enum):
    """Typed SLA compliance outcome for an attestation run."""

    WITHIN_SLA = "within-sla"
    EXCEEDED_SLA = "exceeded-sla"
    NOT_APPLICABLE = "not-applicable"


@dataclass(frozen=True)
class AttestStageTiming:
    """Wall-clock timing for one named attestation stage."""

    stage: str
    seconds: float


@dataclass(frozen=True)
class AttestTimingSnapshot:
    """Eagerly captured wall-clock timings for an attestation run (soldr#5479)."""

    mode: AttestExecutionMode
    total_secs: float
    stages: tuple[AttestStageTiming, ...] = ()
    sla_secs: float = DEFAULT_REMOTE_ATTEST_SLA_SECS
    exit_code: int = 0
    host: str | None = None


@dataclass(frozen=True)
class AttestSlaEvaluation:
    """Pure SLA evaluation result with structured diagnostic lines."""

    verdict: SlaVerdict
    snapshot: AttestTimingSnapshot
    overage_secs: float
    slowest_stage: AttestStageTiming | None
    summary_line: str  # stringly-ok: human-readable diagnostic summary
    warning_line: str | None  # stringly-ok: human-readable SLA breach alert


# stringly: edge
def _mode_label(mode: AttestExecutionMode) -> str:
    match mode:
        case AttestExecutionMode.REMOTE_DELL:
            return "remote-dell"
        case AttestExecutionMode.LOCAL_PROOFT:
            return "local-prooft"
        case _:
            assert_never(mode)


def _format_stages(stages: tuple[AttestStageTiming, ...]) -> str:
    if not stages:
        return "none"
    return ", ".join(f"{item.stage}={item.seconds:.2f}s" for item in stages)


def evaluate_attest_sla(snapshot: AttestTimingSnapshot) -> AttestSlaEvaluation:
    """Evaluate a frozen timing snapshot against its wall-clock SLA budget."""
    total = max(0.0, snapshot.total_secs)
    sla = max(0.0, snapshot.sla_secs)
    slowest = (
        max(snapshot.stages, key=lambda item: item.seconds) if snapshot.stages else None
    )
    mode_label = _mode_label(snapshot.mode)
    host_suffix = f", host={snapshot.host}" if snapshot.host else ""
    if snapshot.mode is AttestExecutionMode.LOCAL_PROOFT:
        summary_line = (
            f"attest-sla [{mode_label}]: total={total:.2f}s "
            f"(exit={snapshot.exit_code}{host_suffix}) "
            f"stages=[{_format_stages(snapshot.stages)}]"
        )
        return AttestSlaEvaluation(
            verdict=SlaVerdict.NOT_APPLICABLE,
            snapshot=snapshot,
            overage_secs=0.0,
            slowest_stage=slowest,
            summary_line=summary_line,
            warning_line=None,
        )
    overage = max(0.0, total - sla)
    exceeded = total > sla
    verdict = SlaVerdict.EXCEEDED_SLA if exceeded else SlaVerdict.WITHIN_SLA
    summary_line = (
        f"attest-sla [{mode_label}]: total={total:.2f}s "
        f"(sla={sla:.0f}s, exit={snapshot.exit_code}{host_suffix}) "
        f"stages=[{_format_stages(snapshot.stages)}]"
    )
    warning_line: str | None = None
    if verdict is SlaVerdict.EXCEEDED_SLA:
        slowest_hint = (
            f" Slowest stage: {slowest.stage} ({slowest.seconds:.2f}s)."
            if slowest is not None
            else ""
        )
        warning_line = (
            f"WARNING [SLA BREACH forge-ci/soldr#5479]: {mode_label} attestation "
            f"took {total:.2f}s (exceeded {sla:.0f}s SLA by +{overage:.2f}s)! "
            f"File a P0 perf bug immediately.{slowest_hint}"
        )
    return AttestSlaEvaluation(
        verdict=verdict,
        snapshot=snapshot,
        overage_secs=overage,
        slowest_stage=slowest,
        summary_line=summary_line,
        warning_line=warning_line,
    )


def emit_attest_sla_report(
    snapshot: AttestTimingSnapshot,
    *,
    stream: TextIO | None = None,
) -> AttestSlaEvaluation:
    """Evaluate `snapshot`, write its breakdown (and SLA breach warning) to `stream`."""
    evaluation = evaluate_attest_sla(snapshot)
    sink = sys.stderr if stream is None else stream
    print(evaluation.summary_line, file=sink, flush=True)
    if evaluation.warning_line is not None:
        print(evaluation.warning_line, file=sink, flush=True)
    return evaluation
